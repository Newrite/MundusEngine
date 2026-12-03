use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, OnceLock};

use mundus_vfs::{FingerprintRead, ResourceFingerprint, Vfs};
use serde::{Deserialize, Serialize};

use crate::records::GeometryLookup;
use crate::{
    BaseGeometry, Bounds, GrassPatch, Placement, Record, Space, SpaceScene, Sun, TerrainLayout,
    WaterSurface, WorldError, WorldIndex, WorldRepresentation, decode, encode, invalid,
    resource_io, resource_validation, validate_id,
};

mod local_publish;
mod startup;
pub use local_publish::persistent::{
    PackedPlacementSource, PlacementLookup, PlacementLookupOutcome, PlacementLookupRequest,
    PlacementLookupResult, PlacementResolveBudget, PlacementResolveReads, ResolvedPlacements,
};
pub use local_publish::{PlacementPagePublisher, PlacementPublishBudget};
pub use startup::{PackedPlacementStartup, PlacementStartupBudget};

const PREFIX: &str = "placement-pages/";
const VERSION: u32 = 1;
const INDEX_VERSION: u32 = 2;
pub(crate) const CELL_METERS: f64 = 256.0;
const PAGE_ROWS: usize = 1024;

/// A storage address. Placement identity is the space ID and the placement's own ID.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementPageId {
    pub cell: [i128; 2],
    pub shard: u64,
}

impl PlacementPageId {
    pub const MAX_ROWS: usize = PAGE_ROWS;

    pub fn cell_for_pose(pose: crate::Pose) -> [i128; 2] {
        pose_cell(pose)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementPage {
    pub id: PlacementPageId,
    /// Union of the actual placement geometry bounds, which can cross cell boundaries.
    pub bounds: Bounds,
    /// Stable base-object IDs. The world index resolves their mesh and texture dependencies.
    pub bases: Vec<String>,
    pub placement_count: usize,
    payload: Payload,
}

impl PlacementPage {
    pub fn byte_len(&self) -> u64 {
        self.payload.byte_len
    }

    /// Content digest of the placement payload in this snapshot.
    pub fn payload_digest(&self) -> &str {
        &self.payload.digest
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    byte_len: u64,
    digest: String,
}

impl Payload {
    fn new(bytes: &[u8]) -> Self {
        Self {
            byte_len: bytes.len() as u64,
            digest: blake3::hash(bytes).to_hex().to_string(),
        }
    }

    fn is_valid(&self) -> bool {
        self.byte_len > 0
            && self.digest.len() == blake3::OUT_LEN * 2
            && self
                .digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }

    fn read(&self, vfs: &Vfs, key: &str) -> Result<Vec<u8>, WorldError> {
        let len = self.byte_len;
        let bytes = vfs
            .read_range_exact_measured(key, 0..len, len)
            .map_err(|error| resource_io(key, error))?
            .bytes;
        if self.digest != blake3::hash(&bytes).to_hex().as_str() {
            return Err(resource_validation(key, invalid("payload digest mismatch")));
        }
        Ok(bytes)
    }
}

/// Validated metadata and placement page descriptors for one cooked space.
pub struct PlacementPages {
    assets: Vfs,
    bodies: Vfs,
    private_environment: bool,
    world: Arc<WorldIndex>,
    surface_world: OnceLock<Arc<WorldIndex>>,
    geometry: Arc<GeometryLookup>,
    space_slot: usize,
    prefix: String,
    index: PageIndex,
    index_fingerprint: ResourceFingerprint,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PageIndex {
    version: u32,
    world: String,
    scene: SpaceScene,
    environment: Option<Payload>,
    placement_count: u64,
    geometry: BTreeMap<String, [u8; 32]>,
    pages: Vec<PlacementPage>,
}

impl Record for PageIndex {
    const CURRENT_VERSION: u32 = INDEX_VERSION;
    const NAME: &'static str = "placement page index";

    fn version(&self) -> u32 {
        self.version
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PageRecord<T> {
    version: u32,
    id: PlacementPageId,
    placements: T,
}

impl Record for PageRecord<Vec<Placement>> {
    const CURRENT_VERSION: u32 = VERSION;
    const NAME: &'static str = "placement page";

    fn version(&self) -> u32 {
        self.version
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EnvironmentRecord {
    version: u32,
    space: String,
    water_surfaces: Vec<WaterSurface>,
    grass_patches: Vec<GrassPatch>,
}

impl Record for EnvironmentRecord {
    const CURRENT_VERSION: u32 = VERSION;
    const NAME: &'static str = "placement page environment";

    fn version(&self) -> u32 {
        self.version
    }
}

impl PlacementPages {
    /// Derive the index key for a world's space. An ordinary cook omits this resource.
    pub fn index_key(world: &str, space: &str) -> String {
        index_key(&space_prefix(world, space))
    }

    /// Catalog directory owned by one world's placement pages.
    pub fn directory_key(world: &str, space: &str) -> String {
        space_prefix(world, space)
    }

    /// Exact authenticated page index, including its environment payload identity.
    pub fn index_fingerprint(&self) -> ResourceFingerprint {
        self.index_fingerprint
    }

    /// Read the index from a cooked snapshot using its already validated world index.
    /// This reads only one resource and retains the mount snapshot for subsequent page reads.
    pub fn read(vfs: &Vfs, world: Arc<WorldIndex>, space: &str) -> Result<Self, WorldError> {
        Self::read_from(vfs, vfs, world, space)
    }

    /// The page owner supplies its index and placement bodies. Meshes, textures, terrain
    /// and the environment remain in the authoritative world assets. The caller supplies
    /// the current world and a page index built for that source generation.
    fn read_from(
        assets: &Vfs,
        bodies: &Vfs,
        world: Arc<WorldIndex>,
        space: &str,
    ) -> Result<Self, WorldError> {
        if world.representation != WorldRepresentation::Cooked {
            return Err(invalid("placement pages require a cooked world index"));
        }
        let space_slot = world
            .spaces
            .iter()
            .position(|entry| entry.id == space)
            .ok_or_else(|| invalid(format!("unknown space {space:?}")))?;
        let prefix = space_prefix(&world.id, space);
        let key = index_key(&prefix);
        let bytes = bodies
            .read(&key)
            .map_err(|error| resource_io(&key, error))?;
        let index_fingerprint = ResourceFingerprint::from_bytes(&bytes);
        let geometry = world.geometry_lookup();
        let index: PageIndex = decode(&bytes).map_err(|error| resource_validation(&key, error))?;
        index
            .validate(&world, &world.spaces[space_slot], &geometry)
            .map_err(|error| resource_validation(&key, error))?;
        Ok(Self {
            assets: assets.clone(),
            bodies: bodies.clone(),
            private_environment: false,
            world,
            surface_world: OnceLock::new(),
            geometry: Arc::new(geometry),
            space_slot,
            prefix,
            index,
            index_fingerprint,
        })
    }

    pub fn terrain_layout(&self) -> Option<&TerrainLayout> {
        self.index.scene.terrain_pages.as_ref()
    }

    pub fn sun(&self) -> Option<Sun> {
        self.index.scene.sun
    }

    /// Complete cooked scene metadata. Only this read needs the water and grass payload.
    pub fn read_metadata(&self) -> Result<SpaceScene, WorldError> {
        let mut scene = self.index.scene.clone();
        let Some(payload) = &self.index.environment else {
            return Ok(scene);
        };
        let key = environment_key(&self.prefix);
        let bytes = payload.read(self.environment_source(), &key)?;
        let load = || {
            let environment: EnvironmentRecord = decode(&bytes)?;
            if environment.space != scene.space
                || (environment.water_surfaces.is_empty() && environment.grass_patches.is_empty())
            {
                return Err(invalid(
                    "invalid placement page environment scope or contents",
                ));
            }
            scene.water_surfaces = environment.water_surfaces;
            scene.grass_patches = environment.grass_patches;
            validate_metadata(
                &scene,
                &self.world,
                &self.world.spaces[self.space_slot],
                &self.geometry,
            )?;
            Ok(scene)
        };
        load().map_err(|error| resource_validation(&key, error))
    }

    /// Payload bytes needed to read water and grass from this immutable snapshot.
    pub fn environment_byte_len(&self) -> u64 {
        self.index
            .environment
            .as_ref()
            .map_or(0, |env| env.byte_len)
    }

    /// Check the effective environment against the current packed page index
    /// without reading the grass and water payload.
    pub fn environment_fingerprint(&self) -> Result<Option<ResourceFingerprint>, WorldError> {
        if !self.environment_source().is_packed_snapshot() {
            return Err(invalid(
                "placement environment fingerprint requires a packed snapshot",
            ));
        }
        let Some(payload) = &self.index.environment else {
            return Ok(None);
        };
        let key = environment_key(&self.prefix);
        let fingerprint = self
            .environment_source()
            .resource_fingerprint(&key, 0)
            .map_err(|error| resource_io(&key, error))?
            .fingerprint;
        if fingerprint.len != payload.byte_len
            || blake3::Hash::from_bytes(fingerprint.digest)
                .to_hex()
                .as_str()
                != payload.digest
        {
            return Err(resource_validation(
                &key,
                invalid("placement environment digest mismatch"),
            ));
        }
        Ok(Some(fingerprint))
    }

    fn environment_source(&self) -> &Vfs {
        if self.private_environment {
            &self.bodies
        } else {
            &self.assets
        }
    }

    /// Mesh supplying the envelope of this placement in the validated snapshot.
    pub(crate) fn placement_mesh(
        &self,
        placement: &Placement,
    ) -> Result<Option<&crate::MeshAsset>, WorldError> {
        let base = self
            .geometry
            .base(&self.world, &placement.base)
            .ok_or_else(|| invalid("missing caster base"))?;
        let crate::BaseGeometry::Mesh { mesh } = &base.geometry else {
            return Ok(None);
        };
        self.geometry
            .mesh(&self.world, mesh)
            .map(Some)
            .ok_or_else(|| invalid("missing caster mesh"))
    }

    /// Conservative world-space geometry bounds, using the same lookup as page validation.
    pub fn placement_bounds(&self, placement: &Placement) -> Result<Bounds, WorldError> {
        placement.bounds_in_space(
            &self.world.spaces[self.space_slot],
            |id| self.geometry.base(&self.world, id),
            |id| self.geometry.mesh(&self.world, id),
        )
    }

    pub fn placement_count(&self) -> u64 {
        self.index.placement_count
    }

    /// The resources used to validate this cooked placement snapshot.
    pub fn source(&self) -> (&Vfs, &Arc<WorldIndex>) {
        (&self.assets, &self.world)
    }

    /// Binds the checked native projection before preparing material-dependent
    /// products. Placement validation, source stamps and entity lookup continue
    /// to use the canonical world supplied when this page snapshot was opened.
    pub fn set_surface_world(
        &self,
        canonical: &Arc<WorldIndex>,
        effective: &Arc<WorldIndex>,
    ) -> Result<(), WorldError> {
        if !Arc::ptr_eq(canonical, &self.world) {
            return Err(invalid(
                "surface projection belongs to a different placement snapshot",
            ));
        }
        if Arc::ptr_eq(canonical, effective) && self.surface_world.get().is_none() {
            return Ok(());
        }
        let current = self.surface_world.get_or_init(|| Arc::clone(effective));
        if Arc::ptr_eq(current, effective) {
            Ok(())
        } else {
            Err(invalid(
                "placement product inputs already have a surface projection",
            ))
        }
    }

    /// Asset and effective material inputs for native product owners.
    pub fn derived_source(&self) -> (&Vfs, &Arc<WorldIndex>) {
        (
            &self.assets,
            self.surface_world.get().unwrap_or(&self.world),
        )
    }

    pub fn space(&self) -> &Space {
        &self.world.spaces[self.space_slot]
    }

    pub fn pages(&self) -> &[PlacementPage] {
        &self.index.pages
    }

    pub fn overlapping(&self, bounds: Bounds) -> impl Iterator<Item = &PlacementPage> {
        let ordered = (0..3).all(|axis| bounds.min[axis] <= bounds.max[axis]);
        self.pages()
            .iter()
            .filter(move |page| ordered && overlaps(bounds, page.bounds))
    }

    pub fn page_key(&self, id: PlacementPageId) -> String {
        page_key(&self.prefix, id)
    }

    fn descriptor(&self, id: PlacementPageId) -> Result<&PlacementPage, WorldError> {
        let slot = self
            .pages()
            .binary_search_by_key(&id, |page| page.id)
            .map_err(|_| invalid(format!("unknown placement page {id:?}")))?;
        Ok(&self.pages()[slot])
    }

    /// Check the body from the same owner as read_page, charging zero payload bytes
    /// for an immutable packed catalog. The descriptor alone cannot prove a winner.
    pub fn page_fingerprint(
        &self,
        id: PlacementPageId,
        max_payload_bytes: u64,
    ) -> Result<FingerprintRead, WorldError> {
        let key = self.page_key(id);
        let page = self.descriptor(id)?;
        let read = self
            .bodies
            .resource_fingerprint(&key, max_payload_bytes)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::InvalidInput
                    && let Ok(len) = self.bodies.resource_len(&key)
                    && len > max_payload_bytes
                {
                    WorldError::ReadGrant {
                        key: key.clone(),
                        required_bytes: len,
                        available_bytes: max_payload_bytes,
                    }
                } else {
                    resource_io(&key, error)
                }
            })?;
        if read.fingerprint.len != page.byte_len()
            || blake3::Hash::from_bytes(read.fingerprint.digest)
                .to_hex()
                .as_str()
                != page.payload_digest()
        {
            return Err(invalid(format!(
                "placement body disagrees with its current index: {key}"
            )));
        }
        Ok(read)
    }

    /// Read and validate one page. Each record retains its authored placement ID.
    pub fn read_page(&self, id: PlacementPageId) -> Result<Vec<Placement>, WorldError> {
        let key = self.page_key(id);
        let page = self.descriptor(id)?;
        let bytes = page.payload.read(&self.bodies, &key)?;
        let result = self.decode_page(page, &bytes);
        result.map_err(|error| resource_validation(&key, error))
    }

    fn decode_page(
        &self,
        page: &PlacementPage,
        bytes: &[u8],
    ) -> Result<Vec<Placement>, WorldError> {
        let record: PageRecord<Vec<Placement>> = decode(bytes)?;
        if record.id != page.id || record.placements.len() != page.placement_count {
            return Err(invalid("placement page address or count mismatch"));
        }
        let mut previous = None;
        for placement in &record.placements {
            validate_id(&placement.id)?;
            if previous.is_some_and(|id| id >= placement.id.as_str())
                || placement_cell(placement) != record.id.cell
            {
                return Err(invalid(
                    "placement page contains unordered IDs or an out-of-cell pose",
                ));
            }
            previous = Some(placement.id.as_str());
        }
        let (bounds, bases) = summarize(
            record.placements.iter(),
            &self.world,
            &self.world.spaces[self.space_slot],
            &self.geometry,
        )?;
        if bounds != page.bounds || !bases.into_iter().eq(page.bases.iter().map(String::as_str)) {
            return Err(invalid(
                "placement page bounds or dependencies do not match its index",
            ));
        }
        Ok(record.placements)
    }
}

impl PageIndex {
    fn geometry_matches(
        &self,
        world: &WorldIndex,
        geometry: &GeometryLookup,
    ) -> Result<bool, WorldError> {
        for (id, expected) in &self.geometry {
            if placement_geometry(world, geometry, id)? != *expected {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn validate(
        &self,
        world: &WorldIndex,
        space: &Space,
        geometry: &GeometryLookup,
    ) -> Result<(), WorldError> {
        if self.world != world.id
            || !self.scene.placements.is_empty()
            || !self.scene.water_surfaces.is_empty()
            || !self.scene.grass_patches.is_empty()
            || self
                .environment
                .as_ref()
                .is_some_and(|payload| !payload.is_valid())
        {
            return Err(invalid("placement page index scope or metadata mismatch"));
        }
        validate_metadata(&self.scene, world, space, geometry)?;

        if !self.geometry_matches(world, geometry)? {
            return Err(invalid("placement page index has stale geometry"));
        }
        let mut total = 0u64;
        let mut bases = BTreeSet::new();
        let mut previous: Option<&PlacementPage> = None;
        for page in &self.pages {
            if !follows(previous, page)
                || !(1..=PAGE_ROWS).contains(&page.placement_count)
                || !page.payload.is_valid()
                || !inside(space.bounds, page.bounds)
                || page.bases.is_empty()
                || page.bases.windows(2).any(|ids| ids[0] >= ids[1])
            {
                return Err(invalid(format!(
                    "invalid placement page descriptor {:?}",
                    page.id
                )));
            }
            bases.extend(page.bases.iter().map(String::as_str));
            total = total
                .checked_add(page.placement_count as u64)
                .ok_or_else(|| invalid("placement page count overflows"))?;
            previous = Some(page);
        }
        if !bases
            .into_iter()
            .eq(self.geometry.keys().map(String::as_str))
        {
            return Err(invalid("placement page geometry proof has wrong base IDs"));
        }
        if total != self.placement_count {
            return Err(invalid(
                "placement page index total does not match page counts",
            ));
        }
        Ok(())
    }
}

pub(crate) fn placement_geometry(
    world: &WorldIndex,
    geometry: &GeometryLookup,
    id: &str,
) -> Result<[u8; 32], WorldError> {
    let base = geometry
        .base(world, id)
        .ok_or_else(|| invalid(format!("unknown placement base {id}")))?;
    let mut hash = blake3::Hasher::new_derive_key("mundus.placement-base-geometry/v1");
    match &base.geometry {
        BaseGeometry::Primitive { primitive } => serde_json::to_writer(&mut hash, primitive),
        BaseGeometry::Mesh { mesh } => {
            let mesh = geometry
                .mesh(world, mesh)
                .ok_or_else(|| invalid(format!("unknown placement geometry {mesh}")))?;
            serde_json::to_writer(
                &mut hash,
                &(
                    mesh.bounds,
                    mesh.skin
                        .map(|skin| (skin.joint_count, skin.palette_translation_bound)),
                ),
            )
        }
    }
    .map_err(|source| WorldError::Json {
        record: "placement geometry",
        source,
    })?;
    Ok(*hash.finalize().as_bytes())
}

fn page_geometry(
    world: &WorldIndex,
    geometry: &GeometryLookup,
    pages: &[PlacementPage],
) -> Result<BTreeMap<String, [u8; 32]>, WorldError> {
    pages
        .iter()
        .flat_map(|page| page.bases.iter().map(String::as_str))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|id| Ok((id.to_owned(), placement_geometry(world, geometry, id)?)))
        .collect()
}

fn validate_metadata(
    scene: &SpaceScene,
    world: &WorldIndex,
    space: &Space,
    geometry: &GeometryLookup,
) -> Result<(), WorldError> {
    if scene.version != SpaceScene::CURRENT_VERSION {
        return Err(WorldError::Version {
            record: SpaceScene::NAME,
            found: scene.version,
            expected: SpaceScene::CURRENT_VERSION,
        });
    }
    scene.validate()?;
    scene.check_in_space(
        space,
        world.representation,
        |id| geometry.base(world, id),
        |id| geometry.mesh(world, id),
    )
}

fn follows(previous: Option<&PlacementPage>, page: &PlacementPage) -> bool {
    match previous {
        Some(previous) if previous.id.cell == page.id.cell => {
            previous.id.shard.checked_add(1) == Some(page.id.shard)
                && previous.placement_count == PAGE_ROWS
        }
        Some(previous) => previous.id.cell < page.id.cell && page.id.shard == 0,
        None => page.id.shard == 0,
    }
}

fn overlaps(a: Bounds, b: Bounds) -> bool {
    (0..3).all(|axis| a.min[axis] <= b.max[axis] && b.min[axis] <= a.max[axis])
}

fn inside(outer: Bounds, inner: Bounds) -> bool {
    outer.contains(inner.min)
        && outer.contains(inner.max)
        && (0..3).all(|axis| inner.min[axis] <= inner.max[axis])
}

pub(crate) fn placement_cell(placement: &Placement) -> [i128; 2] {
    pose_cell(placement.pose)
}

pub(crate) fn pose_cell(pose: crate::Pose) -> [i128; 2] {
    let [x, _, z] = pose.translation;
    // Dividing by 256 leaves enough headroom even at either finite f32 extreme.
    [x, z].map(|position| (f64::from(position) / CELL_METERS).floor() as i128)
}

fn space_prefix(world: &str, space: &str) -> String {
    let scope = blake3::Hasher::new()
        .update(world.as_bytes())
        .update(b"\0")
        .update(space.as_bytes())
        .finalize();
    format!("{PREFIX}{scope}")
}

fn index_key(prefix: &str) -> String {
    format!("{prefix}/index.json")
}

fn environment_key(prefix: &str) -> String {
    format!("{prefix}/environment.json")
}

fn page_key(prefix: &str, id: PlacementPageId) -> String {
    let [x, z] = id.cell;
    let shard = id.shard;
    format!("{prefix}/{x}_{z}_{shard}.json")
}

pub(crate) fn check_namespace(world: &WorldIndex) -> Result<(), WorldError> {
    let keys = world
        .spaces
        .iter()
        .map(|space| &space.scene)
        .chain(world.meshes.iter().map(|mesh| &mesh.key))
        .chain(world.textures.iter().map(|texture| &texture.key));
    for key in keys {
        if key.starts_with(PREFIX) {
            return Err(invalid(format!(
                "resource {key:?} uses the reserved placement page namespace"
            )));
        }
    }
    Ok(())
}

pub(crate) fn write_pages(
    scene: SpaceScene,
    world: &WorldIndex,
    space: &Space,
    geometry: &GeometryLookup,
    write: &mut impl FnMut(&str, &[u8]) -> io::Result<()>,
) -> Result<(), WorldError> {
    write_located_pages(scene, world, space, geometry, write, |_, _| {}).map(drop)
}

fn write_located_pages(
    mut scene: SpaceScene,
    world: &WorldIndex,
    space: &Space,
    geometry: &GeometryLookup,
    write: &mut impl FnMut(&str, &[u8]) -> io::Result<()>,
    mut locate: impl FnMut(&Placement, PlacementPageId),
) -> Result<PageIndex, WorldError> {
    let placements = std::mem::take(&mut scene.placements);
    let mut cells = BTreeMap::<_, Vec<_>>::new();
    for placement in &placements {
        cells
            .entry(placement_cell(placement))
            .or_default()
            .push(placement);
    }

    let prefix = space_prefix(&world.id, &space.id);
    let environment = write_environment(&mut scene, &prefix, write)?;
    let mut pages = Vec::new();
    for (cell, mut rows) in cells {
        encode_cell(
            &prefix,
            cell,
            &mut rows,
            world,
            space,
            geometry,
            |page, key, bytes, rows| {
                write(key, bytes).map_err(|error| resource_io(key, error))?;
                for row in rows {
                    locate(row, page.id);
                }
                pages.push(page);
                Ok(())
            },
        )?;
    }

    let index = PageIndex {
        version: INDEX_VERSION,
        world: world.id.clone(),
        scene,
        environment,
        placement_count: placements.len() as u64,
        geometry: page_geometry(world, geometry, &pages)?,
        pages,
    };
    let key = index_key(&prefix);
    let bytes = encode(&index).map_err(|error| resource_validation(&key, error))?;
    write(&key, &bytes).map_err(|error| resource_io(&key, error))?;
    Ok(index)
}

fn encode_cell(
    prefix: &str,
    cell: [i128; 2],
    rows: &mut [&Placement],
    world: &WorldIndex,
    space: &Space,
    geometry: &GeometryLookup,
    mut emit: impl FnMut(PlacementPage, &str, &[u8], &[&Placement]) -> Result<(), WorldError>,
) -> Result<(), WorldError> {
    rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    for (shard, rows) in rows.chunks(PAGE_ROWS).enumerate() {
        let id = PlacementPageId {
            cell,
            shard: shard as u64,
        };
        let record = PageRecord {
            version: VERSION,
            id,
            placements: rows,
        };
        let key = page_key(prefix, id);
        let (bounds, bases) = summarize(rows.iter().copied(), world, space, geometry)
            .map_err(|error| resource_validation(&key, error))?;
        let bytes = serde_json::to_vec(&record).map_err(|source| WorldError::Json {
            record: PageRecord::<Vec<Placement>>::NAME,
            source,
        })?;
        let page = PlacementPage {
            id,
            bounds,
            bases: bases.into_iter().map(str::to_owned).collect(),
            placement_count: rows.len(),
            payload: Payload::new(&bytes),
        };
        emit(page, &key, &bytes, rows)?;
    }
    Ok(())
}

fn write_environment(
    scene: &mut SpaceScene,
    prefix: &str,
    write: &mut impl FnMut(&str, &[u8]) -> io::Result<()>,
) -> Result<Option<Payload>, WorldError> {
    if scene.water_surfaces.is_empty() && scene.grass_patches.is_empty() {
        return Ok(None);
    }
    let environment = EnvironmentRecord {
        version: VERSION,
        space: scene.space.clone(),
        water_surfaces: std::mem::take(&mut scene.water_surfaces),
        grass_patches: std::mem::take(&mut scene.grass_patches),
    };
    let key = environment_key(prefix);
    let bytes = encode(&environment).map_err(|error| resource_validation(&key, error))?;
    write(&key, &bytes).map_err(|error| resource_io(&key, error))?;
    Ok(Some(Payload::new(&bytes)))
}

fn summarize<'a>(
    rows: impl Iterator<Item = &'a Placement>,
    world: &WorldIndex,
    space: &Space,
    geometry: &GeometryLookup,
) -> Result<(Bounds, BTreeSet<&'a str>), WorldError> {
    let mut bounds = Bounds {
        min: [f32::INFINITY; 3],
        max: [f32::NEG_INFINITY; 3],
    };
    let mut bases = BTreeSet::new();
    for row in rows {
        let row_bounds = row.bounds_in_space(
            space,
            |id| geometry.base(world, id),
            |id| geometry.mesh(world, id),
        )?;
        bounds = bounds.union(row_bounds);
        bases.insert(row.base.as_str());
    }
    Ok((bounds, bases))
}
