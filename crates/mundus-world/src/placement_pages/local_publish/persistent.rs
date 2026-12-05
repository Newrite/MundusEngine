//! Restartable per-space placement authority in a private, immutable-source namespace.
use super::*;
use crate::WORLD_INDEX_KEY;
use crate::placement_overrides::{self, PlacementOverride};
use crate::records_native::NativeCatalog;

mod lookup;
mod projection;
use lookup::LookupSource;
pub use lookup::{
    PlacementLookup, PlacementLookupOutcome, PlacementLookupRequest, PlacementLookupResult,
};
pub use projection::PlacementProjection;
use projection::{ProjectedOverride, ProjectedRoom};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    len: u64,
    digest: [u8; 32],
}
impl From<ResourceFingerprint> for Stamp {
    fn from(fp: ResourceFingerprint) -> Self {
        Self {
            len: fp.len,
            digest: fp.digest,
        }
    }
}
impl From<Stamp> for ResourceFingerprint {
    fn from(fp: Stamp) -> Self {
        Self {
            len: fp.len,
            digest: fp.digest,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ModWinner {
    body: Stamp,
    home: Option<[i128; 2]>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PersistentState {
    version: u32,
    world: String,
    space: String,
    source: [Stamp; 2],
    base_index: Stamp,
    /// Bounds inputs for a canonical scene that was published without placement pages.
    #[serde(skip_serializing_if = "Option::is_none")]
    canonical_geometry: Option<BTreeMap<String, [u8; 32]>>,
    index: Stamp,
    // A bucket is selected by the first byte of the stable ID's hash. The bucket count
    // controls metadata locality, not the number of placements in a space.
    buckets: BTreeMap<u8, Stamp>,
    winners: BTreeMap<String, ModWinner>,
}
impl Record for PersistentState {
    const NAME: &'static str = "persistent placement state";
    const CURRENT_VERSION: u32 = 3;
    fn version(&self) -> u32 {
        self.version
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Locator {
    version: u32,
    bucket: u8,
    rows: BTreeMap<String, PlacementPageId>,
}
impl Record for Locator {
    const NAME: &'static str = "placement ID locator";
    const CURRENT_VERSION: u32 = 1;
    fn version(&self) -> u32 {
        self.version
    }
}

pub struct PackedPlacementSource {
    assets: Vfs,
    world: Arc<NativeWorld>,
    has_record_bases: bool,
    room_geometry: BTreeMap<String, Stamp>,
    retain_lookup_source: bool,
    projection: Option<Arc<PlacementProjection>>,
}

#[derive(Debug, Default)]
pub struct PlacementGeometryDiscovery {
    pub changed_rooms: BTreeSet<String>,
    pub rooms_examined: usize,
    pub metadata_bytes: u64,
}

#[derive(Clone, Copy)]
pub struct PlacementResolveBudget {
    /// Combined canonical scene, mod record, original shard and effective shard reads.
    pub source_bytes: u64,
    /// Private state, page-index and locator payload reads. VFS catalog opening is separate.
    pub metadata_bytes: u64,
    /// Temporary payload writes before the atomic catalog publication.
    pub staged_bytes: u64,
    /// Immutable payload and catalog writes in the final publication.
    pub published_bytes: u64,
    pub max_placements: usize,
    pub max_override_ids: usize,
}

#[derive(Default, Debug)]
pub struct PlacementResolveReads {
    pub metadata_bytes: u64,
    pub canonical_scene_bytes: u64,
    pub override_bytes: u64,
    pub canonical_page_bytes: u64,
    pub effective_page_bytes: u64,
    /// The private namespace was rebuilt after a checked derived resource failed validation.
    pub repaired: bool,
}

struct AttemptError {
    error: WorldError,
    repair: bool,
}
impl From<WorldError> for AttemptError {
    fn from(error: WorldError) -> Self {
        Self {
            error,
            repair: false,
        }
    }
}

// Only call at reads/validation of private derived resources. Authored source errors,
// admission denials, filesystem permissions and CAS races always reach the owner.
fn private(error: WorldError) -> AttemptError {
    AttemptError {
        repair: error.is_damaged_cache_input(),
        error,
    }
}

struct Repair {
    marker: Option<Stamp>,
    previous: Vfs,
}

pub struct ResolvedPlacements {
    pub pages: Arc<PlacementPages>,
    /// Includes mounted world asset inputs, space, scene, effective page index and mod winners.
    pub authority: [u8; 32],
    pub reads: PlacementResolveReads,
    /// Stable content key for the room's canonical spatial and geometry inputs.
    pub geometry_key: [u8; 32],
    /// Stable content key for the checked placement ID buckets.
    pub locator_backing: [u8; 32],
    pub publication: Option<DeltaPublishStats>,
    /// Actual changed effective page addresses, with past and new payloads.
    pub page_changes: Vec<PlacementPageChange>,
    /// Path of the private pack opened by `pages`.
    pub directory: PathBuf,
    lookup_source: Option<Arc<LookupSource>>,
}

#[derive(Debug, Serialize)]
pub struct PlacementPageChange {
    pub id: PlacementPageId,
    pub before: Option<PlacementPageBody>,
    pub after: Option<PlacementPageBody>,
}

#[derive(Debug, Serialize)]
pub struct PlacementPageBody {
    pub bytes: u64,
    pub digest: String,
    pub rows: usize,
}

impl From<&PlacementPage> for PlacementPageBody {
    fn from(page: &PlacementPage) -> Self {
        Self {
            bytes: page.byte_len(),
            digest: page.payload_digest().into(),
            rows: page.placement_count,
        }
    }
}

fn page_changes<'a>(
    before: impl Iterator<Item = &'a PlacementPage>,
    after: impl Iterator<Item = &'a PlacementPage>,
) -> Vec<PlacementPageChange> {
    let mut pages = BTreeMap::<_, [Option<&PlacementPage>; 2]>::new();
    for page in before {
        pages.entry(page.id).or_default()[0] = Some(page);
    }
    for page in after {
        pages.entry(page.id).or_default()[1] = Some(page);
    }
    pages
        .into_iter()
        .filter_map(|(id, [before, after])| {
            if let (Some(before), Some(after)) = (before, after)
                && before.payload_digest() == after.payload_digest()
                && before.bounds == after.bounds
                && before.bases == after.bases
            {
                return None;
            }
            Some(PlacementPageChange {
                id,
                before: before.map(Into::into),
                after: after.map(Into::into),
            })
        })
        .collect()
}

fn cell_pages<'a>(
    pages: &'a [PlacementPage],
    cells: &'a BTreeSet<[i128; 2]>,
) -> impl Iterator<Item = &'a PlacementPage> {
    cells.iter().flat_map(|cell| {
        let start = pages.partition_point(|page| page.id.cell < *cell);
        pages[start..]
            .iter()
            .take_while(|page| page.id.cell == *cell)
    })
}

fn bucket(id: &str) -> u8 {
    blake3::hash(id.as_bytes()).as_bytes()[0]
}
fn bucket_key(prefix: &str, b: u8) -> String {
    format!("{prefix}/canonical/ids-{b:02x}.json")
}
fn canonical_key(prefix: &str, key: &str) -> String {
    format!(
        "{prefix}/canonical/{}",
        key.strip_prefix(prefix).unwrap().trim_start_matches('/')
    )
}
fn state_key(prefix: &str) -> String {
    format!("{prefix}/state.json")
}

fn stamp(vfs: &Vfs, key: &str) -> Result<Stamp, WorldError> {
    Ok(vfs
        .resource_fingerprint(key, 0)
        .map_err(|e| resource_io(key, e))?
        .fingerprint
        .into())
}

fn read_checked(
    vfs: &Vfs,
    key: &str,
    expected: Stamp,
    remaining: &mut u64,
) -> Result<Vec<u8>, WorldError> {
    Ok(read_checked_measured(vfs, key, expected, remaining)?.bytes)
}

fn read_checked_measured(
    vfs: &Vfs,
    key: &str,
    expected: Stamp,
    remaining: &mut u64,
) -> Result<mundus_vfs::RangeRead, WorldError> {
    if stamp(vfs, key)? != expected {
        return Err(resource_validation(
            key,
            invalid("persistent placement resource identity mismatch"),
        ));
    }
    admit(remaining, key, expected.len)?;
    vfs.read_range_exact_measured(key, 0..expected.len, expected.len)
        .map_err(|e| resource_io(key, e))
}

fn read_canonical_index(
    pages: &PlacementPages,
    expected: Stamp,
    remaining: &mut u64,
) -> Result<PageIndex, WorldError> {
    let key = canonical_key(&pages.prefix, &index_key(&pages.prefix));
    let bytes = read_checked(&pages.bodies, &key, expected, remaining)?;
    let index: PageIndex = decode(&bytes).map_err(|error| resource_validation(&key, error))?;
    index
        .validate(&pages.world, pages.space(), &pages.geometry)
        .map_err(|error| resource_validation(&key, error))?;
    Ok(index)
}

impl PackedPlacementSource {
    /// Load the authoritative world once as part of ordinary game startup.
    pub fn load(assets: &Vfs, max_world_bytes: u64) -> Result<Self, WorldError> {
        Self::load_with_catalog(assets, max_world_bytes, |_| Ok(Arc::default()))
    }

    /// Use the same fully resolved World generation as rendering and HLOD.
    pub fn load_prepared(
        assets: &Vfs,
        max_world_bytes: u64,
        world: Arc<NativeWorld>,
    ) -> Result<Self, WorldError> {
        require_packed_assets(assets)?;
        let mut remaining = max_world_bytes;
        world.authenticate_source_header(assets, &mut remaining)?;
        Self::from_authenticated(assets, world)
    }

    /// Apply the accepted native definitions to the authenticated cooked header.
    pub fn load_with_catalog(
        assets: &Vfs,
        max_world_bytes: u64,
        catalog: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeCatalog>, WorldError>,
    ) -> Result<Self, WorldError> {
        Self::load_with_native(assets, max_world_bytes, |header| {
            NativeWorld::new(Arc::clone(header), catalog(header)?).map(Arc::new)
        })
    }

    /// Validate an effective draw variant against the same cooked spatial header.
    pub fn load_with_native(
        assets: &Vfs,
        max_world_bytes: u64,
        prepare: impl FnOnce(&Arc<WorldIndex>) -> Result<Arc<NativeWorld>, WorldError>,
    ) -> Result<Self, WorldError> {
        require_packed_assets(assets)?;
        let mut remaining = max_world_bytes;
        let (bytes, _) = asset(assets, WORLD_INDEX_KEY, &mut remaining)?;
        let authored = Arc::new(WorldIndex::from_bytes(&bytes)?);
        if authored.representation != WorldRepresentation::Cooked {
            return Err(invalid(
                "persistent placement source requires a cooked world",
            ));
        }
        let world = prepare(&authored)?;
        if world.source_header() != &authored {
            return Err(invalid(
                "prepared placement world disagrees with packed header",
            ));
        }
        Self::from_authenticated(assets, world)
    }

    fn from_authenticated(assets: &Vfs, world: Arc<NativeWorld>) -> Result<Self, WorldError> {
        if world.representation != WorldRepresentation::Cooked {
            return Err(invalid(
                "persistent placement source requires a cooked world",
            ));
        }
        Ok(Self {
            has_record_bases: !world.record_bases.is_empty(),
            world,
            assets: assets.clone(),
            room_geometry: BTreeMap::new(),
            retain_lookup_source: false,
            projection: None,
        })
    }

    /// Compare cooked room metadata against effective geometry before any room is admitted.
    /// The caller merges the mismatches with ordinary startup consumers and per-ID overrides.
    pub fn discover_geometry_changes(
        &mut self,
        per_room_metadata_bytes: u64,
        current: impl Fn() -> bool,
    ) -> Result<PlacementGeometryDiscovery, WorldError> {
        let mut discovery = PlacementGeometryDiscovery::default();
        let geometry = self.world.geometry_lookup();
        let mut bases = BTreeMap::new();
        for space in &self.world.spaces {
            if !current() {
                return Err(invalid("placement source generation changed"));
            }
            if self.world.prepared_scene_fingerprint(&space.id).is_some()
                || (self.world.graph().is_some()
                    && self
                        .world
                        .source_space(&space.id)
                        .is_some_and(|source| source != space))
            {
                discovery.changed_rooms.insert(space.id.clone());
                discovery.rooms_examined += 1;
                continue;
            }
            if !self.has_record_bases {
                continue;
            }
            match self.room_input(space, &geometry, &mut bases, per_room_metadata_bytes)? {
                Some((room, stale, bytes)) => {
                    if stale {
                        discovery.changed_rooms.insert(space.id.clone());
                    }
                    discovery.metadata_bytes += bytes;
                    if self.has_canonical_page_index(space)? {
                        self.room_geometry.insert(space.id.clone(), room);
                    }
                }
                None => {
                    // A missing cooked product is rebuilt from the ordinary scene.
                    discovery.changed_rooms.insert(space.id.clone());
                }
            }
            discovery.rooms_examined += 1;
        }
        Ok(discovery)
    }

    fn has_canonical_page_index(&self, space: &Space) -> Result<bool, WorldError> {
        if self.world.prepared_scene_fingerprint(&space.id).is_some()
            || (self.world.graph().is_some()
                && self
                    .world
                    .source_space(&space.id)
                    .is_none_or(|source| source.scene != space.scene))
        {
            return Ok(false);
        }
        let key = PlacementPages::index_key(&self.world.id, &space.id);
        let index = self
            .assets
            .first_packed_file_mount(&key)
            .map_err(|error| resource_io(&key, error))?;
        let scene = self
            .assets
            .first_packed_file_mount(&space.scene)
            .map_err(|error| resource_io(&space.scene, error))?;
        // A later first index is a checked candidate. Its appearance must not invalidate
        // the cached canonical source against which its exact bytes will be compared.
        Ok(matches!((index, scene), (Some(index), Some(scene)) if index <= scene))
    }

    fn room_input(
        &self,
        space: &Space,
        geometry: &GeometryLookup,
        bases: &mut BTreeMap<String, [u8; 32]>,
        mut remaining: u64,
    ) -> Result<Option<(Stamp, bool, u64)>, WorldError> {
        let key = PlacementPages::index_key(&self.world.id, &space.id);
        let (bytes, _) = match asset(&self.assets, &key, &mut remaining) {
            Err(WorldError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            result => result?,
        };
        let bytes_decoded = bytes.len() as u64;
        let index: PageIndex = decode(&bytes).map_err(|error| resource_validation(&key, error))?;
        if index.world != self.world.id || index.scene.space != space.id {
            return Err(resource_validation(
                &key,
                invalid("wrong placement geometry proof scope"),
            ));
        }
        let mut expected = BTreeMap::new();
        for id in index
            .pages
            .iter()
            .flat_map(|page| &page.bases)
            .collect::<BTreeSet<_>>()
        {
            let fingerprint = if let Some(&known) = bases.get(id) {
                known
            } else {
                let fingerprint = placement_geometry(&self.world, geometry, id)?;
                bases.insert(id.clone(), fingerprint);
                fingerprint
            };
            expected.insert(id.as_str(), fingerprint);
        }
        if expected
            .keys()
            .copied()
            .ne(index.geometry.keys().map(String::as_str))
        {
            return Err(resource_validation(
                &key,
                invalid("placement geometry proof has wrong base IDs"),
            ));
        }
        let stale = expected
            .iter()
            .any(|(id, digest)| index.geometry.get(*id) != Some(digest));
        let bytes = serde_json::to_vec(&(space, expected)).map_err(|source| WorldError::Json {
            record: "placement source geometry",
            source,
        })?;
        Ok(Some((
            ResourceFingerprint::from_bytes(&bytes).into(),
            stale,
            bytes_decoded,
        )))
    }

    /// Keep the resolved snapshot's locator and override metadata for later lookup preparation.
    pub fn with_lookup(mut self) -> Self {
        self.retain_lookup_source = true;
        self
    }

    /// Resolve every selected room against the same immutable accepted profile.
    pub fn with_projection(mut self, projection: Arc<PlacementProjection>) -> Self {
        self.projection = Some(projection);
        self
    }

    pub fn world(&self) -> &Arc<NativeWorld> {
        &self.world
    }

    /// Mounts contain the complete current precedence order for per-ID mod records.
    /// Hold the source owner's generation fence through this call. The callback is
    /// checked at admission, immediately before publication and before returning pages.
    pub fn resolve(
        &self,
        space: &str,
        mounts: &Vfs,
        cache_root: &Path,
        budget: PlacementResolveBudget,
        current: impl Fn() -> bool,
    ) -> Result<ResolvedPlacements, WorldError> {
        self.resolve_with_cooked_candidates(
            space,
            mounts,
            cache_root,
            budget,
            &BTreeSet::new(),
            current,
        )
    }

    /// Resolve on a worker whose owner may withdraw the request. The cheap,
    /// sticky predicate is also polled during private catalog lock waits.
    pub fn resolve_if_current(
        &self,
        space: &str,
        mounts: &Vfs,
        cache_root: &Path,
        budget: PlacementResolveBudget,
        current: impl Fn() -> bool,
    ) -> Result<ResolvedPlacements, WorldError> {
        self.resolve_with_cooked_candidates_if_current(
            space,
            mounts,
            cache_root,
            budget,
            &BTreeSet::new(),
            current,
        )
    }

    /// Resolve private pages for an editor that revalidates its authoring
    /// proof at the catalogue commit boundary.
    pub fn resolve_guarded(
        &self,
        space: &str,
        mounts: &Vfs,
        cache_root: &Path,
        budget: PlacementResolveBudget,
        guard: PublicationGuard<'_>,
    ) -> Result<ResolvedPlacements, WorldError> {
        self.resolve_current(
            space,
            mounts,
            cache_root,
            budget,
            &BTreeSet::new(),
            SourceRequest::Guarded(guard),
        )
    }

    /// Verify explicit cooked candidates on a worker that can be withdrawn
    /// while it waits to open or publish the private catalogue.
    pub fn resolve_with_cooked_candidates_if_current(
        &self,
        space: &str,
        mounts: &Vfs,
        cache_root: &Path,
        budget: PlacementResolveBudget,
        cooked: &BTreeSet<String>,
        current: impl Fn() -> bool,
    ) -> Result<ResolvedPlacements, WorldError> {
        self.resolve_current(
            space,
            mounts,
            cache_root,
            budget,
            cooked,
            SourceRequest::Withdrawable(&current),
        )
    }

    /// Verify explicitly mounted cooked placement candidates against canonical
    /// output before publishing or handing off the effective room. Per-ID mods
    /// remain a separate authority and never validate against their own output.
    pub fn resolve_with_cooked_candidates(
        &self,
        space: &str,
        mounts: &Vfs,
        cache_root: &Path,
        budget: PlacementResolveBudget,
        cooked: &BTreeSet<String>,
        current: impl Fn() -> bool,
    ) -> Result<ResolvedPlacements, WorldError> {
        self.resolve_current(
            space,
            mounts,
            cache_root,
            budget,
            cooked,
            SourceRequest::Fenced(&current),
        )
    }

    fn resolve_current(
        &self,
        space: &str,
        mounts: &Vfs,
        cache_root: &Path,
        budget: PlacementResolveBudget,
        cooked: &BTreeSet<String>,
        current: SourceRequest<'_>,
    ) -> Result<ResolvedPlacements, WorldError> {
        if !current.is_current() {
            return Err(invalid("placement source generation changed"));
        }
        let space = self.world.require_space(space)?;
        let (scene, scene_mount) = match self.world.prepared_scene_fingerprint(&space.id) {
            Some(fingerprint) => (fingerprint, None),
            None => {
                let receipt = self
                    .assets
                    .resource_fingerprint(&space.scene, 0)
                    .map_err(|error| resource_io(&space.scene, error))?;
                (receipt.fingerprint, Some(receipt.mount_index))
            }
        };
        if scene_mount.is_none() && !cooked.is_empty() {
            return Err(invalid(format!(
                "packed placement candidates cannot replace graph-prepared scene {}/{}",
                self.world.id, space.id
            )));
        }
        let room_proof = if let Some(&room) = self.room_geometry.get(&space.id) {
            Some(room)
        } else if self.has_record_bases && self.has_canonical_page_index(space)? {
            self.room_input(
                space,
                &self.world.geometry_lookup(),
                &mut BTreeMap::new(),
                budget.metadata_bytes,
            )?
            .map(|(room, _, _)| room)
        } else {
            None
        };
        let room =
            match room_proof {
                Some(proof) => proof,
                None => ResourceFingerprint::from_bytes(&serde_json::to_vec(space).map_err(
                    |source| WorldError::Json {
                        record: "placement source space",
                        source,
                    },
                )?)
                .into(),
            };
        let source = [room, scene.into()];
        let prefix = space_prefix(&self.world.id, &space.id);
        let mut hash = blake3::Hasher::new_derive_key("mundus.persistent-placement-namespace/v2");
        update_room_scope(&mut hash, &prefix, &self.world, space);
        for s in source {
            hash.update(&s.len.to_le_bytes());
            hash.update(&s.digest);
        }
        let directory = cache_root.join(hash.finalize().to_hex().as_str());
        let override_dir = format!("placement-overrides/{}/{}", self.world.id, space.id);
        let mut inputs = BTreeMap::new();
        for key in mounts
            .packed_directory_keys(&override_dir, budget.max_override_ids)
            .map_err(|e| resource_io(&override_dir, e))?
        {
            let id = key[override_dir.len() + 1..]
                .strip_suffix(".json")
                .ok_or_else(|| invalid("unexpected placement override key"))?;
            if placement_overrides::key(&self.world.id, &space.id, id)? != key {
                return Err(invalid("noncanonical placement override key"));
            }
            inputs.insert(id.to_owned(), stamp(mounts, &key)?);
        }
        let projected = match &self.projection {
            Some(projection) => projection.room(&self.world.id, &space.id)?,
            None => None,
        };
        if let Some(projected) = projected {
            for (id, operation) in projected {
                if inputs.insert(id.clone(), operation.stamp).is_some() {
                    return Err(invalid(format!(
                        "keyed placement and legacy override intersect at {}/{}/{}",
                        self.world.id, space.id, id
                    )));
                }
            }
        }
        if inputs.len() > budget.max_override_ids {
            return Err(invalid("effective placement override IDs exceed grant"));
        }
        let mut ctx = Resolution {
            owner: self,
            space,
            source,
            room_proof: room_proof.is_some(),
            scene_mount,
            prefix,
            directory,
            mounts,
            inputs,
            projected,
            cooked,
            budget,
            metadata: budget.metadata_bytes,
            data: budget.source_bytes,
            reads: Default::default(),
            page_changes: Vec::new(),
        };
        let result = match current.mount(&ctx.directory) {
            Ok(m) => ctx.restore(Vfs::new(vec![m]), current),
            Err(e) if e.kind() == io::ErrorKind::NotFound => ctx.cold(current, None),
            Err(e) => Err(resource_io("placement cache catalog", e)),
        }?;
        if !current.is_current() {
            return Err(invalid(
                "placement source generation changed before handoff",
            ));
        }
        Ok(result)
    }
}

fn require_packed_assets(assets: &Vfs) -> Result<(), WorldError> {
    if !assets.is_packed_snapshot() {
        return Err(invalid("placement source requires immutable packed assets"));
    }
    Ok(())
}

impl NativeWorld {
    /// Authenticate the exact packed header selected by this checked world.
    /// A typed selection reads the package's own layer before VFS overlays.
    pub fn authenticate_source_header(
        &self,
        assets: &Vfs,
        remaining: &mut u64,
    ) -> Result<ResourceFingerprint, WorldError> {
        let key = self.source_header_key();
        let selected = self
            .source_header_mount()
            .map(|mount| {
                assets
                    .authored_layer(mount)
                    .ok_or_else(|| invalid("selected world header mount is unavailable"))
            })
            .transpose()?;
        let (bytes, fingerprint) = asset(selected.as_ref().unwrap_or(assets), key, remaining)?;
        if WorldIndex::from_bytes(&bytes)? != **self.source_header() {
            return Err(invalid(format!(
                "prepared world disagrees with packed header {key}"
            )));
        }
        Ok(fingerprint)
    }
}

fn update_room_scope(hash: &mut blake3::Hasher, prefix: &str, world: &NativeWorld, space: &Space) {
    hash.update(prefix.as_bytes());
    if let Some(graph) = world.graph() {
        hash.update(b"\0typed-room\0");
        hash.update(graph.world_key().to_string().as_bytes());
        hash.update(&[0]);
        let space = graph
            .space_key(&space.id)
            .expect("accepted graph owns every room");
        hash.update(space.to_string().as_bytes());
    }
}

struct Resolution<'a> {
    owner: &'a PackedPlacementSource,
    space: &'a Space,
    source: [Stamp; 2],
    room_proof: bool,
    scene_mount: Option<usize>,
    prefix: String,
    directory: PathBuf,
    mounts: &'a Vfs,
    inputs: BTreeMap<String, Stamp>,
    projected: Option<&'a ProjectedRoom>,
    cooked: &'a BTreeSet<String>,
    budget: PlacementResolveBudget,
    metadata: u64,
    data: u64,
    reads: PlacementResolveReads,
    page_changes: Vec<PlacementPageChange>,
}

impl Resolution<'_> {
    fn projected(&self, id: &str) -> Option<&ProjectedOverride> {
        self.projected.and_then(|room| room.get(id))
    }

    fn has_cooked_bodies(&self) -> bool {
        if self.cooked.is_empty() {
            return false;
        }
        let index = index_key(&self.prefix);
        let environment = environment_key(&self.prefix);
        self.cooked
            .iter()
            .any(|key| key != &index && key != &environment)
    }

    fn check_cooked_candidates(
        &self,
        base_index: Stamp,
        environment: Option<ResourceFingerprint>,
        canonical: Option<&PageIndex>,
    ) -> Result<(), WorldError> {
        if self.cooked.is_empty() {
            return Ok(());
        }
        let mut verified = 0;
        let mut check = |key: String, expected: Option<ResourceFingerprint>| {
            if self.cooked.contains(&key) {
                let winner = self
                    .owner
                    .assets
                    .resource_fingerprint(&key, 0)
                    .map_err(|error| resource_io(&key, error))?;
                if Some(winner.fingerprint) != expected {
                    return Err(resource_validation(
                        &key,
                        invalid(
                            "explicit cooked placement candidate disagrees with the canonical scene; publish the matching scene and pages or use per-ID overrides",
                        ),
                    ));
                }
                verified += 1;
            }
            Ok(())
        };
        check(index_key(&self.prefix), Some(base_index.into()))?;
        check(environment_key(&self.prefix), environment)?;
        if let Some(index) = canonical {
            for page in &index.pages {
                let key = page_key(&self.prefix, page.id);
                if self.cooked.contains(&key) {
                    let digest = blake3::Hash::from_hex(&page.payload.digest)
                        .map_err(|error| resource_validation(&key, invalid(error.to_string())))?;
                    check(
                        key,
                        Some(ResourceFingerprint {
                            len: page.payload.byte_len,
                            digest: *digest.as_bytes(),
                        }),
                    )?;
                }
            }
        }
        if verified != self.cooked.len() {
            return Err(invalid(
                "explicit cooked placement candidate is outside the canonical page index; publish the matching scene and pages or use per-ID overrides",
            ));
        }
        Ok(())
    }

    fn check_environment(
        &mut self,
        canonical: Option<ResourceFingerprint>,
        base_index: Stamp,
    ) -> Result<(), WorldError> {
        let Some(scene_mount) = self.scene_mount else {
            return Ok(());
        };
        let optional = |key: &str| match self.owner.assets.resource_fingerprint(key, 0) {
            Ok(read) => Ok(Some(read)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(resource_io(key, e)),
        };
        let error =
            || invalid("current packed placement environment disagrees with the canonical scene");
        let body = optional(&environment_key(&self.prefix))?;
        if body
            .as_ref()
            .is_some_and(|b| b.mount_index >= scene_mount && Some(b.fingerprint) != canonical)
        {
            return Err(error());
        }
        let key = index_key(&self.prefix);
        let Some(index) = optional(&key)?.filter(|i| i.mount_index >= scene_mount) else {
            return Ok(());
        };
        if index.fingerprint != base_index.into() {
            let bytes = read_checked(
                &self.owner.assets,
                &key,
                index.fingerprint.into(),
                &mut self.metadata,
            )?;
            let parsed: PageIndex = decode(&bytes)?;
            if parsed.world != self.owner.world.id || parsed.scene.space != self.space.id {
                return Err(error());
            }
            let declared = parsed
                .environment
                .map(|p| {
                    if !p.is_valid() {
                        return Err(error());
                    }
                    let digest = blake3::Hash::from_hex(&p.digest).map_err(|_| error())?;
                    Ok(ResourceFingerprint {
                        len: p.byte_len,
                        digest: *digest.as_bytes(),
                    })
                })
                .transpose()?;
            if declared != canonical {
                return Err(error());
            }
        }
        // An index at this priority explicitly references the effective body. A lower
        // body can satisfy that reference, including when a mod publishes just the index.
        if canonical.is_some() && body.map(|b| b.fingerprint) != canonical {
            return Err(error());
        }
        Ok(())
    }
    fn pages(&mut self, bodies: &Vfs, index: Stamp) -> Result<Arc<PlacementPages>, AttemptError> {
        let key = index_key(&self.prefix);
        if stamp(bodies, &key).map_err(private)? != index {
            return Err(private(invalid(
                "effective placement index differs from state",
            )));
        }
        admit(&mut self.metadata, &key, index.len)?;
        let mut pages = PlacementPages::read_from(
            &self.owner.assets,
            bodies,
            self.owner.world.clone(),
            &self.space.id,
        )
        .map_err(private)?;
        pages.private_environment = true;
        if pages.placement_count() > self.budget.max_placements as u64 {
            return Err(invalid("effective placement count exceeds grant").into());
        }
        for p in pages.pages() {
            pages.page_fingerprint(p.id, 0).map_err(private)?;
        }
        Ok(Arc::new(pages))
    }

    fn finish(
        &mut self,
        pages: Arc<PlacementPages>,
        marker: Stamp,
        state: PersistentState,
        canonical: Option<PageIndex>,
        publication: Option<DeltaPublishStats>,
    ) -> ResolvedPlacements {
        self.reads.metadata_bytes = self.budget.metadata_bytes - self.metadata;
        let mut geometry = blake3::Hasher::new_derive_key("mundus.placement-room-geometry/v1");
        update_room_scope(&mut geometry, &self.prefix, &self.owner.world, self.space);
        for stamp in self.source {
            geometry.update(&stamp.len.to_le_bytes());
            geometry.update(&stamp.digest);
        }
        for (id, fingerprint) in &pages.index.geometry {
            geometry.update(id.as_bytes());
            geometry.update(&[0]);
            geometry.update(fingerprint);
        }
        for (id, winner) in &state.winners {
            geometry.update(id.as_bytes());
            geometry.update(&[0]);
            geometry.update(&winner.body.len.to_le_bytes());
            geometry.update(&winner.body.digest);
        }
        let mut locator = blake3::Hasher::new_derive_key("mundus.placement-locator-backing/v1");
        for (bucket, stamp) in &state.buckets {
            locator.update(&[*bucket]);
            locator.update(&stamp.len.to_le_bytes());
            locator.update(&stamp.digest);
        }
        let mut authority = blake3::Hasher::new_derive_key("mundus.effective-placement-input/v2");
        update_room_scope(&mut authority, &self.prefix, &self.owner.world, self.space);
        authority.update(&marker.digest);
        let lookup_source = (self.owner.retain_lookup_source && self.mounts.is_packed_snapshot())
            .then(|| {
                let distinct_mounts = !self.owner.assets.shares_packed_snapshot(self.mounts);
                Arc::new(LookupSource::new(
                    distinct_mounts.then(|| self.mounts.clone()),
                    self.owner.projection.clone(),
                    state,
                    canonical,
                    self.budget.max_placements,
                ))
            });
        ResolvedPlacements {
            pages,
            authority: *authority.finalize().as_bytes(),
            reads: std::mem::take(&mut self.reads),
            geometry_key: *geometry.finalize().as_bytes(),
            locator_backing: *locator.finalize().as_bytes(),
            publication,
            page_changes: std::mem::take(&mut self.page_changes),
            directory: self.directory.clone(),
            lookup_source,
        }
    }

    fn cold(
        &mut self,
        current: SourceRequest<'_>,
        repair: Option<Repair>,
    ) -> Result<ResolvedPlacements, WorldError> {
        let mut scene = if let Some((scene, read_bytes)) = self.owner.world.read_projected_scene(
            &self.owner.assets,
            &self.space.id,
            &mut self.data,
        )? {
            self.reads.canonical_scene_bytes = read_bytes;
            scene
        } else {
            let bytes = read_checked(
                &self.owner.assets,
                &self.space.scene,
                self.source[1],
                &mut self.data,
            )?;
            self.reads.canonical_scene_bytes = bytes.len() as u64;
            SpaceScene::from_bytes(&bytes)?
        };
        if scene.space != self.space.id || scene.placements.len() > self.budget.max_placements {
            return Err(invalid(
                "wrong canonical placement scene or count exceeds grant",
            ));
        }
        let world = &self.owner.world;
        let geometry = world.geometry_lookup();
        let (winners, effective_scene) = if self.inputs.is_empty() {
            scene.check_in_space(
                self.space,
                world.representation,
                |id| geometry.base(world, id),
                |id| geometry.mesh(world, id),
            )?;
            (BTreeMap::new(), None)
        } else {
            let mut resolver = ResidentPlacementOverrides::new(world, &scene, 0)?;
            let ids = self
                .inputs
                .keys()
                .filter(|id| self.projected(id).is_none())
                .cloned()
                .collect();
            let plan = resolver.prepare(
                self.mounts,
                &ids,
                PlacementSource { base: 0, mounts: 0 },
                self.data,
            )?;
            admit(
                &mut self.data,
                "placement override inputs",
                plan.payload_bytes_read(),
            )?;
            self.reads.override_bytes = plan.payload_bytes_read();
            resolver.apply(plan, PlacementSource { base: 0, mounts: 0 })?;
            if let Some(projected) = self.projected {
                for (id, operation) in projected {
                    operation.check_canonical(
                        &self.space.id,
                        id,
                        resolver.effective(id).is_some(),
                    )?;
                    operation.check_row(world, self.space, &geometry)?;
                }
            }
            let winners = self
                .inputs
                .iter()
                .map(|(id, &body)| {
                    (
                        id.clone(),
                        ModWinner {
                            body,
                            home: self
                                .projected(id)
                                .map_or_else(
                                    || resolver.effective(id),
                                    |operation| operation.change.row(),
                                )
                                .map(placement_cell),
                        },
                    )
                })
                .collect();
            let mut effective = Vec::new();
            let retained = resolver
                .effective_rows()
                .filter(|row| self.projected(&row.id).is_none());
            let projected = self
                .projected
                .into_iter()
                .flat_map(|room| room.values().filter_map(|operation| operation.change.row()));
            for p in retained.chain(projected) {
                if effective.len() >= self.budget.max_placements {
                    return Err(invalid("effective placement count exceeds grant"));
                }
                effective.push(p.clone());
            }
            drop(resolver);
            let base_rows = std::mem::take(&mut scene.placements);
            let effective_scene = SpaceScene {
                placements: effective,
                ..scene.clone()
            };
            scene.placements = base_rows;
            (winners, Some(effective_scene))
        };
        let stage = tempfile::tempdir().map_err(|e| resource_io("placement seed stage", e))?;
        let mut left = self.budget.staged_bytes;
        let mut keys = Vec::new();
        let mut aliases = Vec::new();
        let mut buckets = BTreeMap::<u8, BTreeMap<String, PlacementPageId>>::new();
        let mut put = |key: &str, bytes: &[u8]| -> io::Result<()> {
            stage_bytes(stage.path(), key, bytes, &mut left).map_err(io::Error::other)?;
            keys.push(key.to_owned());
            Ok(())
        };
        let mut base_index = None;
        let mut index = None;
        let mut environment = None;
        let has_cooked_bodies = self.has_cooked_bodies();
        let index_resource = index_key(&self.prefix);
        let environment_resource = environment_key(&self.prefix);
        let unmodified = effective_scene.is_none();
        let canonical = write_located_pages(
            scene,
            world,
            self.space,
            &geometry,
            &mut |key, bytes| {
                if key == environment_resource {
                    environment = Some(ResourceFingerprint::from_bytes(bytes));
                    if unmodified {
                        put(key, bytes)?;
                    }
                    return Ok(());
                }
                if key == index_resource {
                    base_index = Some(ResourceFingerprint::from_bytes(bytes).into());
                    if unmodified {
                        index = base_index;
                    }
                }
                let canonical = canonical_key(&self.prefix, key);
                put(&canonical, bytes)?;
                if unmodified {
                    aliases.push((key.to_owned(), canonical));
                }
                Ok(())
            },
            |p, id| {
                buckets
                    .entry(bucket(&p.id))
                    .or_default()
                    .insert(p.id.clone(), id);
            },
        )?;
        let canonical_geometry =
            (self.owner.has_record_bases && !self.room_proof).then(|| canonical.geometry.clone());
        let mut stamps = BTreeMap::new();
        for (bucket, rows) in buckets {
            let key = bucket_key(&self.prefix, bucket);
            let bytes = encode(&Locator {
                version: 1,
                bucket,
                rows,
            })?;
            put(&key, &bytes).map_err(|e| resource_io(&key, e))?;
            stamps.insert(bucket, ResourceFingerprint::from_bytes(&bytes).into());
        }
        if let Some(effective_scene) = effective_scene {
            write_pages(
                effective_scene,
                world,
                self.space,
                &geometry,
                &mut |key, bytes| {
                    if key == index_resource {
                        index = Some(ResourceFingerprint::from_bytes(bytes).into());
                    }
                    put(key, bytes)
                },
            )?;
        }
        let state = PersistentState {
            version: PersistentState::CURRENT_VERSION,
            world: world.id.clone(),
            space: self.space.id.clone(),
            source: self.source,
            base_index: base_index.expect("canonical index emitted"),
            canonical_geometry,
            index: index.expect("effective index emitted"),
            buckets: stamps,
            winners,
        };
        self.check_environment(environment, state.base_index)?;
        self.check_cooked_candidates(
            state.base_index,
            environment,
            has_cooked_bodies.then_some(&canonical),
        )?;
        let key = state_key(&self.prefix);
        let bytes = encode(&state)?;
        if (bytes.len() as u64)
            .checked_add(state.index.len)
            .is_none_or(|n| n > self.metadata)
        {
            return Err(invalid(
                "persistent state and page index exceed metadata grant",
            ));
        }
        put(&key, &bytes).map_err(|e| resource_io(&key, e))?;
        let expected = ResourceFingerprint::from_bytes(&bytes).into();

        let staged = Vfs::new(vec![
            Mount::loose(stage.path()).map_err(|e| resource_io(&key, e))?,
        ]);
        let (expected_marker, removed) = if let Some(previous) = &repair {
            let max_keys = self
                .budget
                .max_placements
                .saturating_mul(2)
                .saturating_add(261);
            let keys_kept: BTreeSet<_> = keys
                .iter()
                .map(String::as_str)
                .chain(aliases.iter().map(|(key, _)| key.as_str()))
                .collect();
            let removed = previous
                .previous
                .packed_directory_keys(&self.prefix, max_keys)
                .map_err(|e| resource_io(&self.prefix, e))?
                .into_iter()
                .filter(|k| !keys_kept.contains(k.as_str()))
                .collect::<Vec<_>>();
            (previous.marker.map(Into::into), removed)
        } else {
            (None, Vec::new())
        };
        let changed: Vec<_> = keys.iter().map(String::as_str).collect();
        let removed: Vec<_> = removed.iter().map(String::as_str).collect();
        let aliases: Vec<_> = aliases
            .iter()
            .map(|(key, source)| (key.as_str(), source.as_str()))
            .collect();
        let delta = DeltaPublication {
            marker: &key,
            expected_marker,
            changed: &changed,
            removed: &removed,
            aliases: &aliases,
            max_written_bytes: self.budget.published_bytes,
        };
        if !current.is_current() {
            return Err(invalid("placement source changed before bootstrap"));
        }
        let stats = if repair.is_some() {
            current.repair(&staged, &self.directory, delta)
        } else {
            current.publish(&staged, &self.directory, delta)
        }
        .map_err(|e| resource_io(&key, e))?;
        let packed = current.packed(&self.directory)?;
        if stamp(&packed, &key)? != expected {
            return Err(resource_io(
                &key,
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "placement seed superseded before handoff",
                ),
            ));
        }
        let pages = self.pages(&packed, state.index).map_err(|e| e.error)?;
        if !unmodified {
            self.page_changes = page_changes(canonical.pages.iter(), pages.pages().iter());
        }
        let canonical = (has_cooked_bodies || (self.owner.retain_lookup_source && !unmodified))
            .then_some(canonical);
        self.reads.repaired = repair.is_some();
        Ok(self.finish(pages, expected, state, canonical, Some(stats)))
    }

    fn restore(
        &mut self,
        pack: Vfs,
        current: SourceRequest<'_>,
    ) -> Result<ResolvedPlacements, WorldError> {
        let key = state_key(&self.prefix);
        let saved = match pack.resource_fingerprint(&key, 0) {
            Ok(read) => Some(read.fingerprint.into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(resource_io(&key, e)),
        };
        if let Some(saved) = saved {
            match self.warm(&pack, saved, current) {
                Ok(value) => return Ok(value),
                Err(error) if !error.repair => return Err(error.error),
                Err(_) => (),
            }
        }
        if !current.is_current() {
            return Err(invalid("placement source changed before private repair"));
        }
        self.cold(
            current,
            Some(Repair {
                marker: saved,
                previous: pack,
            }),
        )
    }

    fn warm(
        &mut self,
        pack: &Vfs,
        saved: Stamp,
        current: SourceRequest<'_>,
    ) -> Result<ResolvedPlacements, AttemptError> {
        let key = state_key(&self.prefix);
        let bytes = read_checked(pack, &key, saved, &mut self.metadata).map_err(private)?;
        let mut state: PersistentState = decode(&bytes).map_err(private)?;
        drop(bytes);
        if state.world != self.owner.world.id
            || state.space != self.space.id
            || state.source != self.source
            || state.canonical_geometry.is_some()
                != (self.owner.has_record_bases && !self.room_proof)
        {
            return Err(private(invalid(
                "persistent placement state does not match source",
            )));
        }
        if let Some(proof) = &state.canonical_geometry {
            let geometry = self.owner.world.geometry_lookup();
            for (id, fingerprint) in proof {
                if placement_geometry(&self.owner.world, &geometry, id).map_err(private)?
                    != *fingerprint
                {
                    return Err(private(invalid(
                        "persistent canonical placements have stale geometry",
                    )));
                }
            }
        }
        if state.winners.len() > self.budget.max_override_ids {
            return Err(invalid("previous placement winners exceed grant").into());
        }
        for id in state.winners.keys() {
            placement_overrides::key(&state.world, &state.space, id).map_err(private)?;
        }
        let pages = self.pages(pack, state.index)?;
        let environment = pages.environment_fingerprint().map_err(private)?;
        self.check_environment(environment, state.base_index)?;
        let mut canonical = if self.has_cooked_bodies() {
            Some(
                read_canonical_index(&pages, state.base_index, &mut self.metadata)
                    .map_err(private)?,
            )
        } else {
            None
        };
        self.check_cooked_candidates(state.base_index, environment, canonical.as_ref())?;
        let ids: BTreeSet<String> = self
            .inputs
            .keys()
            .chain(state.winners.keys())
            .filter(|id| self.inputs.get(*id).copied() != state.winners.get(*id).map(|w| w.body))
            .cloned()
            .collect();
        if ids.is_empty() {
            if stamp(&current.packed(&self.directory)?, &key)? != saved {
                return Err(resource_io(
                    &key,
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "placement state superseded during validation",
                    ),
                )
                .into());
            }
            return Ok(self.finish(pages, saved, state, canonical, None));
        }
        // Only a new mod or a withdrawal needs the immutable base placement. Replacing
        // one active Put/Remove with another uses the old writer's verified effective cell.
        let need_base: BTreeSet<_> = ids
            .iter()
            .filter(|id| {
                self.projected(id).is_some()
                    || !state.winners.contains_key(*id)
                    || !self.inputs.contains_key(*id)
            })
            .map(String::as_str)
            .collect();
        let mut base_rows = self.base_rows(pack, &state, &need_base, &pages, &mut canonical)?;
        let mut edits = PlacementChanges {
            world: state.world.clone(),
            space: state.space.clone(),
            changes: Vec::new(),
        };
        let mut homes = HashMap::new();
        let mut loaded = BTreeMap::new();
        for id in ids {
            let base = base_rows.remove(&id);
            let old = match state.winners.get(&id) {
                Some(w) => w.home,
                None => base.as_ref().map(placement_cell),
            };
            let before = if let Some(cell) = old {
                if let std::collections::btree_map::Entry::Vacant(entry) = loaded.entry(cell) {
                    let first = pages.pages().partition_point(|p| p.id.cell < cell);
                    let tail = &pages.pages()[first..];
                    let length = tail.partition_point(|p| p.id.cell == cell);
                    let prev = self.data;
                    entry.insert(
                        load_cell(&pages, &tail[..length], &mut self.data).map_err(private)?,
                    );
                    self.reads.effective_page_bytes += prev - self.data;
                }
                homes.insert(id.clone(), cell);
                Some(
                    loaded[&cell]
                        .get(&id)
                        .ok_or_else(|| {
                            private(invalid("effective placement missing from recorded home"))
                        })?
                        .clone(),
                )
            } else {
                None
            };
            if !state.winners.contains_key(&id) && before != base {
                return Err(private(invalid(
                    "unoverridden placement disagrees with canonical source",
                )));
            }
            let after = if let Some(body) = self.inputs.get(&id).copied() {
                let row = if let Some(projected) = self.projected(&id) {
                    projected.check_canonical(&self.space.id, &id, base.is_some())?;
                    projected.check_row(&pages.world, self.space, &pages.geometry)?;
                    projected.change.row().cloned()
                } else {
                    let key = placement_overrides::key(&state.world, &state.space, &id)?;
                    let bytes = read_checked(self.mounts, &key, body, &mut self.data)?;
                    self.reads.override_bytes += body.len;
                    match placement_overrides::decode_winner(
                        &pages.world,
                        self.space,
                        &pages.geometry,
                        &id,
                        &bytes,
                        body.into(),
                    )? {
                        PlacementOverride::Put { placement } => Some(placement),
                        PlacementOverride::Remove {} => None,
                    }
                };
                state.winners.insert(
                    id.clone(),
                    ModWinner {
                        body,
                        home: row.as_ref().map(placement_cell),
                    },
                );
                row
            } else {
                state.winners.remove(&id);
                base
            };
            if before != after {
                edits.changes.push(PlacementChange { id, before, after });
            }
        }
        let mut count = pages.placement_count() as i128;
        for delta in &edits.changes {
            count += i128::from(delta.after.is_some()) - i128::from(delta.before.is_some());
            if let Some(cell) = delta.new_cell()
                && let std::collections::btree_map::Entry::Vacant(entry) = loaded.entry(cell)
            {
                let first = pages.pages().partition_point(|p| p.id.cell < cell);
                let tail = &pages.pages()[first..];
                let length = tail.partition_point(|p| p.id.cell == cell);
                let prev = self.data;
                entry.insert(load_cell(&pages, &tail[..length], &mut self.data).map_err(private)?);
                self.reads.effective_page_bytes += prev - self.data;
            }
        }
        if count < 0 || count > self.budget.max_placements as i128 {
            return Err(invalid("effective placement count exceeds grant").into());
        }
        let before = Arc::clone(&pages);
        let affected_cells: BTreeSet<_> = edits
            .changes
            .iter()
            .flat_map(|edit| [edit.old_cell(), edit.new_cell()].into_iter().flatten())
            .collect();
        let mut store = Store {
            directory: self.directory.clone(),
            pages,
            homes,
            source: self.source.map(Into::into),
            marker: Some(saved.into()),
        };
        let stats = store.publish(
            &edits,
            PlacementPublishBudget {
                read_body_bytes: 0,
                staged_bytes: self.budget.staged_bytes,
                published_bytes: self.budget.published_bytes,
            },
            current,
            loaded,
            &key,
            |index| {
                state.index = index.into();
                let bytes = encode(&state)?;
                if (bytes.len() as u64)
                    .checked_add(index.len)
                    .is_none_or(|bytes| bytes > self.budget.metadata_bytes)
                {
                    return Err(invalid(
                        "next persistent placement state exceeds metadata grant",
                    ));
                }
                Ok(bytes)
            },
        )?;
        self.page_changes = page_changes(
            cell_pages(before.pages(), &affected_cells),
            cell_pages(store.pages.pages(), &affected_cells),
        );
        let marker = store.marker.expect("current persistent state");
        Ok(self.finish(store.pages, marker.into(), state, canonical, Some(stats)))
    }

    fn base_rows(
        &mut self,
        pack: &Vfs,
        state: &PersistentState,
        ids: &BTreeSet<&str>,
        pages: &PlacementPages,
        canonical: &mut Option<PageIndex>,
    ) -> Result<BTreeMap<String, Placement>, AttemptError> {
        let mut groups = BTreeMap::<u8, Vec<&str>>::new();
        for &id in ids {
            groups.entry(bucket(id)).or_default().push(id);
        }
        let mut wanted = BTreeMap::<PlacementPageId, BTreeSet<&str>>::new();
        for (b, ids) in groups {
            let Some(&fp) = state.buckets.get(&b) else {
                continue;
            };
            let key = bucket_key(&self.prefix, b);
            let bytes = read_checked(pack, &key, fp, &mut self.metadata).map_err(private)?;
            let loc: Locator = decode(&bytes).map_err(private)?;
            if loc.rows.len() > self.budget.max_placements {
                return Err(invalid("stable placement bucket exceeds grant").into());
            }
            if loc.bucket != b
                || loc
                    .rows
                    .keys()
                    .any(|id| bucket(id) != b || validate_id(id).is_err())
            {
                return Err(private(invalid("invalid stable placement bucket")));
            }
            for id in ids {
                if let Some(&address) = loc.rows.get(id) {
                    wanted.entry(address).or_default().insert(id);
                }
            }
        }
        let mut result = BTreeMap::new();
        if wanted.is_empty() {
            return Ok(result);
        }
        if canonical.is_none() {
            *canonical = Some(
                read_canonical_index(pages, state.base_index, &mut self.metadata)
                    .map_err(private)?,
            );
        }
        let index = canonical.as_ref().expect("checked canonical index");
        for (id, mut needed) in wanted {
            let slot = index
                .pages
                .binary_search_by_key(&id, |p| p.id)
                .map_err(|_| private(invalid("locator points outside canonical page index")))?;
            let desc = &index.pages[slot];
            let key = canonical_key(&self.prefix, &pages.page_key(id));
            admit(&mut self.data, &key, desc.byte_len())?;
            let bytes = desc.payload.read(pack, &key).map_err(private)?;
            self.reads.canonical_page_bytes += desc.byte_len();
            for row in pages.decode_page(desc, &bytes).map_err(private)? {
                if needed.remove(row.id.as_str()) {
                    result.insert(row.id.clone(), row);
                }
            }
            if !needed.is_empty() {
                return Err(private(invalid(
                    "canonical placement is absent from its recorded shard",
                )));
            }
        }
        Ok(result)
    }
}
