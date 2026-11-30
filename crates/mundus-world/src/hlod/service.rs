//! Reconcile current placement inputs and publish native HLOD products into a derived pack.

pub mod node_packet;

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mundus_vfs::{
    DeltaPublication, DeltaPublishStats, Mount, PublicationGuard, ResourceFingerprint, Vfs,
    publish_delta, publish_delta_guarded, repair_private_delta_growth_guarded,
};
use serde::{Deserialize, Serialize};
use tempfile::{TempDir, tempdir};

use super::cache::HlodPlacementCache;
use super::{
    HlodGroupCell, HlodGroupId, HlodPageIngestion, HlodPlacementIndex, HlodPlan, HlodReadBudget,
    HlodRequest, HlodScope,
};
use crate::{PlacementPages, Record, WorldError, decode, invalid, resource_io, validate_id};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HlodProductTarget {
    pub world: String,
    pub space: String,
    pub profile: String,
    /// Builder version and effective settings of the representation.
    pub recipe: [u8; 32],
}

impl HlodProductTarget {
    fn prefix(&self) -> Result<String, WorldError> {
        for id in [&self.world, &self.space, &self.profile] {
            validate_id(id)?;
        }
        let prefix = format!("hlod/{}/{}/{}", self.world, self.space, self.profile);
        mundus_vfs::validate_key(&prefix).map_err(|error| resource_io(&prefix, error))?;
        Ok(prefix)
    }

    fn same_owner(&self, other: &Self) -> bool {
        self.world == other.world && self.space == other.space && self.profile == other.profile
    }
}

#[derive(Clone, Copy)]
pub struct HlodPublicationGrant {
    /// Combined manifest and input cache byte limit, on read and write.
    pub metadata_bytes: u64,
    /// Maximum bytes streamed by any one native builder job.
    pub product_bytes: u64,
    /// Sum of candidate product bodies on private staging storage.
    pub staged_product_bytes: u64,
    /// Complete delta write limit, including VFS catalog metadata.
    pub write_bytes: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Body {
    len: u64,
    digest: [u8; 32],
}

impl From<ResourceFingerprint> for Body {
    fn from(source: ResourceFingerprint) -> Self {
        Self {
            len: source.len,
            digest: source.digest,
        }
    }
}

impl From<Body> for ResourceFingerprint {
    fn from(source: Body) -> Self {
        Self {
            len: source.len,
            digest: source.digest,
        }
    }
}

impl Body {
    fn of(bytes: &[u8]) -> Self {
        ResourceFingerprint::from_bytes(bytes).into()
    }
}

/// A current group input. The representation supplies the hash of its complete
/// effective donor closure, including dependencies beyond the placement group.
pub struct HlodProductJob {
    pub id: HlodGroupId,
    pub placements: [u8; 32],
    pub donors: [u8; 32],
    /// The caller can use this before starting native allocations. The writer
    /// also enforces this bound on every write.
    pub byte_grant: u64,
}

/// Dependencies of the representation actually published for a group.
pub struct HlodProductInputs {
    pub placements: [u8; 32],
    pub donors: [u8; 32],
}

/// Disk identity only. Each consumer validates bytes and holds its own residency receipt.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HlodProduct {
    pub cell: HlodGroupCell,
    pub placements: [u8; 32],
    pub donors: [u8; 32],
    body: Body,
}

impl HlodProduct {
    pub fn fingerprint(&self) -> ResourceFingerprint {
        self.body.into()
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    revision: u64,
    target: HlodProductTarget,
    placement_cache: Option<Body>,
    products: Vec<HlodProduct>,
}

impl Record for Manifest {
    const CURRENT_VERSION: u32 = 1;
    const NAME: &'static str = "HLOD product manifest";

    fn version(&self) -> u32 {
        self.version
    }
}

/// One open, private derived store snapshot. Use a fresh snapshot after a publish
/// or a CAS rejection. Authored sources are opened separately by the caller.
#[derive(Clone)]
pub struct HlodProductService {
    output: PathBuf,
    derived: Vfs,
    target: HlodProductTarget,
    prefix: String,
    marker: String,
    cache_key: String,
    grant: HlodPublicationGrant,
    predecessor: Option<Body>,
    prior: Option<Arc<Manifest>>,
    cache: Option<Arc<HlodPlacementCache>>,
}

impl HlodProductService {
    pub fn open(
        output: &Path,
        target: HlodProductTarget,
        grant: HlodPublicationGrant,
    ) -> Result<Self, WorldError> {
        Self::open_with(output, target, grant, Mount::packed)
    }

    pub fn open_if_current(
        output: &Path,
        target: HlodProductTarget,
        grant: HlodPublicationGrant,
        current: impl Fn() -> bool,
    ) -> Result<Self, WorldError> {
        Self::open_with(output, target, grant, |path| {
            Mount::packed_if_current(path, current)
        })
    }

    fn open_with(
        output: &Path,
        target: HlodProductTarget,
        grant: HlodPublicationGrant,
        open_mount: impl FnOnce(&Path) -> io::Result<Mount>,
    ) -> Result<Self, WorldError> {
        let prefix = target.prefix()?;
        let marker = format!("{prefix}/manifest.json");
        let cache_key = format!("{prefix}/placements.bin");
        let (derived, _) = open_derived(output, open_mount)?;
        let predecessor = fingerprint(&derived, &marker)?;
        let mut cache = None;
        let mut prior = None;
        if let Some(body) = predecessor {
            let remaining = grant
                .metadata_bytes
                .checked_sub(body.len)
                .ok_or_else(|| invalid("HLOD manifest exceeds the metadata read grant"))?;
            let read = derived
                .read_range_exact_measured(&marker, 0..body.len, body.len)
                .map_err(|error| resource_io(&marker, error))?;
            let manifest: Manifest = decode(&read.bytes)?;
            if Body::of(&read.bytes) != body
                || !manifest.target.same_owner(&target)
                || manifest.revision == 0
                || !manifest
                    .products
                    .windows(2)
                    .all(|pair| pair[0].cell < pair[1].cell)
                || manifest
                    .products
                    .iter()
                    .any(|product| product.body.len == 0)
            {
                return Err(invalid("invalid HLOD product manifest"));
            }
            if let Some(expected) = manifest.placement_cache {
                if fingerprint(&derived, &cache_key)? != Some(expected) {
                    return Err(invalid(
                        "HLOD manifest placement cache fingerprint mismatch",
                    ));
                }
                cache = Some(Arc::new(HlodPlacementCache::read(
                    &derived, &cache_key, remaining,
                )?));
            }
            prior = Some(Arc::new(manifest));
        }
        Ok(Self {
            output: output.into(),
            derived,
            target,
            prefix,
            marker,
            cache_key,
            grant,
            predecessor,
            prior,
            cache,
        })
    }

    pub fn target(&self) -> &HlodProductTarget {
        &self.target
    }

    pub fn product_key(&self, cell: HlodGroupCell) -> String {
        let (tier, [x, z]) = match cell {
            HlodGroupCell::Cell(coord) => ("cell", coord),
            HlodGroupCell::Parent(coord) => ("parent", coord),
        };
        format!("{}/groups/{tier}/{x}/{z}.bin", self.prefix)
    }

    /// The first request uses persisted placement summaries when present. Subsequent
    /// requests can pass the current live index. Neither path makes products available.
    pub fn ingest<'a, F>(
        &'a self,
        pages: &'a PlacementPages,
        scope: HlodScope,
        request: HlodRequest,
        previous: Option<&'a HlodPlacementIndex>,
        max_cell_input_bytes: u64,
        base_fingerprint: F,
    ) -> Result<HlodPageIngestion<'a, F>, WorldError>
    where
        F: FnMut(&str, &mut HlodReadBudget) -> Result<[u8; 32], WorldError>,
    {
        if let (None, Some(cache)) = (previous, &self.cache) {
            return cache.ingest(
                pages,
                scope,
                request,
                max_cell_input_bytes,
                base_fingerprint,
            );
        }
        HlodPageIngestion::new(
            pages,
            scope,
            request,
            previous,
            max_cell_input_bytes,
            base_fingerprint,
        )
    }

    /// Plan exact current builds in group order. Return None from `donors` only
    /// when the policy withdraws a group. An incomplete dependency proof is an
    /// error and keeps the previously published disk generation intact.
    pub fn prepare(
        &self,
        plan: HlodPlan,
        donors: impl FnMut(&HlodGroupId, [u8; 32]) -> Result<Option<[u8; 32]>, WorldError>,
    ) -> Result<HlodBuild, WorldError> {
        self.prepare_with_coverage(plan, [], donors)
    }

    /// Explicitly owned groups can also depend on terrain when their placement
    /// membership is empty. The caller still supplies the full donor proof.
    pub fn prepare_with_coverage(
        &self,
        plan: HlodPlan,
        coverage: impl IntoIterator<Item = HlodGroupCell>,
        mut donors: impl FnMut(&HlodGroupId, [u8; 32]) -> Result<Option<[u8; 32]>, WorldError>,
    ) -> Result<HlodBuild, WorldError> {
        self.prepare_with_inputs(plan, coverage, |id, placements| {
            Ok(donors(id, placements)?.map(|donors| HlodProductInputs { placements, donors }))
        })
    }

    /// Use the representation's exact placement proof when it consumes a subset
    /// of the validated source group. A missing proof withdraws the group.
    pub fn prepare_with_inputs(
        &self,
        plan: HlodPlan,
        coverage: impl IntoIterator<Item = HlodGroupCell>,
        mut inputs: impl FnMut(&HlodGroupId, [u8; 32]) -> Result<Option<HlodProductInputs>, WorldError>,
    ) -> Result<HlodBuild, WorldError> {
        if plan.index.world != self.target.world || plan.index.space != self.target.space {
            return Err(invalid("HLOD build targets a different world or space"));
        }
        let mut groups = plan.index.groups.clone();
        let empty = blake3::derive_key("mundus-world:hlod-empty-placement-coverage:v1", b"");
        for group in coverage {
            if !plan.index.scope.includes_group(group) {
                return Err(invalid(
                    "HLOD explicit coverage group is outside the current scope",
                ));
            }
            groups.entry(group).or_insert(empty);
        }
        let mut products = BTreeMap::new();
        let mut jobs = VecDeque::new();
        for (cell, placements) in groups {
            let id = HlodGroupId {
                world: self.target.world.clone(),
                space: self.target.space.clone(),
                cell,
            };
            let Some(HlodProductInputs { placements, donors }) = inputs(&id, placements)? else {
                continue;
            };
            if let Some(prior) = self.prior.as_ref().filter(|old| old.target == self.target)
                && let Ok(slot) = prior.products.binary_search_by_key(&cell, |old| old.cell)
            {
                let old = &prior.products[slot];
                if old.placements == placements
                    && old.donors == donors
                    && retained_body(&self.derived, &self.product_key(cell), old.body)?
                {
                    products.insert(cell, old.clone());
                    continue;
                }
            }
            jobs.push_back(HlodProductJob {
                id,
                placements,
                donors,
                byte_grant: 0,
            });
        }
        let reused = products.len();
        Ok(HlodBuild {
            service: self.clone(),
            plan,
            jobs,
            products,
            stage: None,
            changed: Vec::new(),
            staged_product_bytes: 0,
            reused,
        })
    }
}

#[derive(Clone, Copy)]
struct DerivedCatalog {
    root: [u8; 32],
    digest: [u8; 32],
}

fn open_derived(
    output: &Path,
    open_mount: impl FnOnce(&Path) -> io::Result<Mount>,
) -> Result<(Vfs, Option<DerivedCatalog>), WorldError> {
    match open_mount(output) {
        Ok(mount) => {
            let catalogue = mount.catalog_digest().map(|digest| DerivedCatalog {
                root: mount.root_identity(),
                digest,
            });
            Ok((Vfs::new(vec![mount]), catalogue))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((Vfs::new(vec![]), None)),
        Err(error) => Err(resource_io(&output.display().to_string(), error)),
    }
}

fn fingerprint(vfs: &Vfs, key: &str) -> Result<Option<Body>, WorldError> {
    match vfs.resource_fingerprint(key, 0) {
        Ok(read) => Ok(Some(read.fingerprint.into())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(resource_io(key, error)),
    }
}

fn retained_body(vfs: &Vfs, key: &str, expected: Body) -> Result<bool, WorldError> {
    if fingerprint(vfs, key)? != Some(expected) {
        return Ok(false);
    }
    match vfs.resource_len(key) {
        Ok(len) => Ok(len == expected.len),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(resource_io(key, error)),
    }
}

/// A bounded transaction under construction. Candidate storage is private and
/// remains outside the authoritative pack until the complete transaction commits.
pub struct HlodBuild {
    service: HlodProductService,
    plan: HlodPlan,
    jobs: VecDeque<HlodProductJob>,
    products: BTreeMap<HlodGroupCell, HlodProduct>,
    stage: Option<TempDir>,
    changed: Vec<String>,
    staged_product_bytes: u64,
    reused: usize,
}

impl HlodBuild {
    pub fn pending(&self) -> usize {
        self.jobs.len()
    }

    /// Execute at most `max_jobs` deterministic sequential native jobs. Each
    /// builder consumes current source bytes under its own input/read policy.
    pub fn advance(
        &mut self,
        max_jobs: usize,
        mut build: impl FnMut(&HlodProductJob, &mut dyn Write) -> Result<(), WorldError>,
    ) -> Result<usize, WorldError> {
        let mut completed = 0;
        while completed < max_jobs {
            let Some(job) = self.jobs.front_mut() else {
                break;
            };
            let available = self.service.grant.staged_product_bytes - self.staged_product_bytes;
            job.byte_grant = self.service.grant.product_bytes.min(available);
            if job.byte_grant == 0 {
                return Err(invalid("HLOD candidate product staging grant exhausted"));
            }
            let key = self.service.product_key(job.id.cell);
            let stage = ensure_stage(&mut self.stage)?;
            let mut body = ProductWriter::new(stage_file(stage, &key)?, job.byte_grant);
            build(job, &mut body)?;
            let body = body.complete().map_err(|error| resource_io(&key, error))?;
            if body.len == 0 {
                return Err(invalid("HLOD native builder returned an empty product"));
            }
            self.staged_product_bytes += body.len;
            self.products.insert(
                job.id.cell,
                HlodProduct {
                    cell: job.id.cell,
                    placements: job.placements,
                    donors: job.donors,
                    body,
                },
            );
            self.changed.push(key);
            self.jobs.pop_front();
            completed += 1;
        }
        Ok(completed)
    }

    /// Call synchronously from the authority owner with its current request and index.
    /// Keep that authority serialized throughout this call. The VFS CAS independently
    /// checks the previous disk marker under the publisher lock.
    pub fn publish(
        self,
        live_request: HlodRequest,
        live_index: Option<&HlodPlacementIndex>,
    ) -> Result<HlodPublished, WorldError> {
        self.publish_inner(live_request, live_index, None)
    }

    /// Publish from a worker for an owner that can revoke the request while
    /// publication is queued. The receipt still needs live owner acceptance.
    pub fn publish_if_current(
        self,
        request: HlodRequest,
        predecessor: Option<&HlodPlacementIndex>,
        current: impl Fn() -> bool,
    ) -> Result<HlodPublished, WorldError> {
        self.publish_guarded(
            request,
            predecessor,
            PublicationGuard::request_only(&current),
        )
    }

    pub fn publish_guarded(
        self,
        request: HlodRequest,
        predecessor: Option<&HlodPlacementIndex>,
        guard: PublicationGuard<'_>,
    ) -> Result<HlodPublished, WorldError> {
        self.publish_inner(request, predecessor, Some(guard))
    }

    fn publish_inner(
        self,
        live_request: HlodRequest,
        live_index: Option<&HlodPlacementIndex>,
        guard: Option<PublicationGuard<'_>>,
    ) -> Result<HlodPublished, WorldError> {
        if guard.is_some_and(|guard| !guard.is_current()) {
            return Err(invalid("HLOD publication request was withdrawn"));
        }
        if !self.jobs.is_empty() {
            return Err(invalid("HLOD publication has unfinished native builds"));
        }
        let Self {
            service,
            plan,
            products,
            mut stage,
            mut changed,
            reused,
            ..
        } = self;
        let index = plan
            .accept(live_request, live_index)
            .ok_or_else(|| invalid("HLOD publication request or predecessor changed"))?;

        let cache_bytes = index
            .pages
            .is_some()
            .then(|| HlodPlacementCache::encode(&index, service.grant.metadata_bytes))
            .transpose()?;
        let placement_cache = cache_bytes.as_deref().map(Body::of);
        let prior_cache = service
            .prior
            .as_ref()
            .and_then(|prior| prior.placement_cache);
        let mut removed = Vec::new();
        if prior_cache != placement_cache {
            if let Some(bytes) = &cache_bytes {
                write_stage(&mut stage, &service.cache_key, bytes)?;
                changed.push(service.cache_key.clone());
            } else {
                removed.push(service.cache_key.clone());
            }
        }
        if let Some(prior) = &service.prior {
            removed.extend(
                prior
                    .products
                    .iter()
                    .filter(|old| !products.contains_key(&old.cell))
                    .map(|old| service.product_key(old.cell)),
            );
        }
        let products: Vec<_> = products.into_values().collect();
        let prior_revision = service.prior.as_ref().map_or(0, |prior| prior.revision);
        let mut manifest = Manifest {
            version: Manifest::CURRENT_VERSION,
            revision: prior_revision,
            target: service.target.clone(),
            placement_cache,
            products,
        };
        let built = manifest.products.len() - reused;
        if !changed.is_empty() || !removed.is_empty() || service.prior.as_deref() != Some(&manifest)
        {
            manifest.revision = prior_revision
                .checked_add(1)
                .ok_or_else(|| invalid("HLOD manifest revision exhausted"))?;
            let available =
                service.grant.metadata_bytes - placement_cache.map_or(0, |entry| entry.len);
            let mut writer = ProductWriter::new(
                stage_file(ensure_stage(&mut stage)?, &service.marker)?,
                available,
            );
            serde_json::to_writer(&mut writer, &manifest).map_err(|source| WorldError::Json {
                record: Manifest::NAME,
                source,
            })?;
            writer
                .complete()
                .map_err(|error| resource_io(&service.marker, error))?;
            changed.push(service.marker.clone());
        }

        let changed: Vec<_> = changed.iter().map(String::as_str).collect();
        let removed: Vec<_> = removed.iter().map(String::as_str).collect();
        let delta = DeltaPublication {
            marker: &service.marker,
            expected_marker: service.predecessor.map(Into::into),
            changed: &changed,
            removed: &removed,
            aliases: &[],
            max_written_bytes: service.grant.write_bytes,
        };
        let stats = publish_staged_delta(
            stage.as_ref(),
            &service.output,
            delta,
            DeltaGuard::Marker(guard),
        )?;
        Ok(HlodPublished {
            index,
            products: manifest.products,
            built,
            reused,
            stats,
        })
    }
}

enum DeltaGuard<'a> {
    Marker(Option<PublicationGuard<'a>>),
    PrivateCatalog(Option<[u8; 32]>, PublicationGuard<'a>),
}

fn publish_staged_delta(
    stage: Option<&TempDir>,
    output: &Path,
    delta: DeltaPublication<'_>,
    guard: DeltaGuard<'_>,
) -> Result<DeltaPublishStats, WorldError> {
    let marker = delta.marker;
    let staged = match stage {
        Some(stage) => Vfs::new(vec![
            Mount::loose(stage.path()).map_err(|error| resource_io(marker, error))?,
        ]),
        None => Vfs::new(vec![]),
    };
    match guard {
        DeltaGuard::PrivateCatalog(digest, guard) => {
            repair_private_delta_growth_guarded(&staged, output, delta, digest, guard)
        }
        DeltaGuard::Marker(Some(guard)) => publish_delta_guarded(&staged, output, delta, guard),
        DeltaGuard::Marker(None) => publish_delta(&staged, output, delta),
    }
    .map_err(|error| resource_io(marker, error))
}

pub struct HlodPublished {
    pub index: HlodPlacementIndex,
    pub products: Vec<HlodProduct>,
    pub built: usize,
    pub reused: usize,
    pub stats: DeltaPublishStats,
}

fn ensure_stage(stage: &mut Option<TempDir>) -> Result<&TempDir, WorldError> {
    if stage.is_none() {
        *stage = Some(tempdir().map_err(|error| resource_io("HLOD staging", error))?);
    }
    Ok(stage.as_ref().expect("staging directory was created"))
}

fn stage_file(stage: &TempDir, key: &str) -> Result<File, WorldError> {
    let path = stage.path().join(key);
    fs::create_dir_all(path.parent().expect("staged key has a parent"))
        .and_then(|()| File::create(path))
        .map_err(|error| resource_io(key, error))
}

fn write_stage(stage: &mut Option<TempDir>, key: &str, bytes: &[u8]) -> Result<(), WorldError> {
    stage_file(ensure_stage(stage)?, key)?
        .write_all(bytes)
        .map_err(|error| resource_io(key, error))
}

struct ProductWriter {
    file: File,
    hash: blake3::Hasher,
    grant: u64,
    len: u64,
}

impl ProductWriter {
    fn new(file: File, grant: u64) -> Self {
        Self {
            file,
            hash: blake3::Hasher::new(),
            grant,
            len: 0,
        }
    }

    fn complete(mut self) -> io::Result<Body> {
        self.flush()?;
        Ok(Body {
            len: self.len,
            digest: *self.hash.finalize().as_bytes(),
        })
    }
}

impl Write for ProductWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.grant - self.len {
            return Err(io::Error::other(
                "HLOD native product exceeds its write grant",
            ));
        }
        let written = self.file.write(bytes)?;
        self.hash.update(&bytes[..written]);
        self.len += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
