//! Incremental placement and effective asset inputs for spatial HLOD.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, btree_map, btree_set};
use std::io;
use std::iter::Peekable;
use std::sync::Arc;

use mundus_vfs::{ResourceFingerprint, Vfs};

use crate::placement_pages::{CELL_METERS, placement_cell};
use crate::records::GeometryLookup;
use crate::{
    BaseGeometry, Bounds, Placement, PlacementMarker, PlacementPageId, PlacementPages, SpaceScene,
    WorldError, WorldIndex, invalid, resource_io, validate_id,
};

pub mod cache;
pub mod donors;
pub mod forest_canopy;
pub mod forest_geometry;
pub mod forest_visual;
mod node;
pub mod node_packet;
pub mod placement_contributions;
pub mod selection;
pub mod service;

pub use node::{HlodLevel, HlodNode};

/// A 256 m placement cell or its 512 m parent. Both use signed world X/Z coordinates.
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum HlodGroupCell {
    Cell([i128; 2]),
    Parent([i128; 2]),
}

impl HlodGroupCell {
    pub fn for_placement(placement: &Placement) -> Self {
        Self::Cell(placement_cell(placement))
    }

    /// Return the aligned 2×2 child coordinates of a representable parent.
    pub fn child_cells(self) -> Option<[[i128; 2]; 4]> {
        let Self::Parent([x, z]) = self else {
            return None;
        };
        let (x, z) = (x.checked_mul(2)?, z.checked_mul(2)?);
        Some([[x, z], [x, z + 1], [x + 1, z], [x + 1, z + 1]])
    }

    /// Return this group's horizontal footprint within the current space.
    pub fn bounds(self, mut space: Bounds) -> Option<Bounds> {
        let (cell, width) = match self {
            Self::Cell(cell) => (cell, CELL_METERS),
            Self::Parent(cell) => (cell, CELL_METERS * 2.0),
        };
        for (axis, coordinate) in [0, 2].into_iter().zip(cell) {
            let start = coordinate as f64 * width;
            space.min[axis] = f64::from(space.min[axis]).max(start) as f32;
            space.max[axis] = f64::from(space.max[axis]).min(start + width) as f32;
            if !(space.min[axis] < space.max[axis]) {
                return None;
            }
        }
        Some(space)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct HlodGroupId {
    pub world: String,
    pub space: String,
    pub cell: HlodGroupCell,
}

/// Policy coverage in placement cells. With parents enabled, a partially selected parent
/// includes all four of its cells, so its input never represents a partial footprint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HlodScope {
    rectangle: Option<[[i128; 2]; 2]>,
    parents: bool,
}

impl HlodScope {
    pub fn all(parents: bool) -> Self {
        Self {
            rectangle: None,
            parents,
        }
    }

    pub fn rectangle(min: [i128; 2], max: [i128; 2], parents: bool) -> Result<Self, WorldError> {
        if (0..2).any(|axis| min[axis] > max[axis]) {
            return Err(invalid("inverted HLOD placement scope"));
        }
        let rectangle = if parents {
            [parent(min), parent(max)]
        } else {
            [min, max]
        };
        Ok(Self {
            rectangle: Some(rectangle),
            parents,
        })
    }

    fn contains(self, cell: [i128; 2]) -> bool {
        let position = if self.parents { parent(cell) } else { cell };
        self.contains_position(position)
    }

    fn includes_group(self, group: HlodGroupCell) -> bool {
        match group {
            HlodGroupCell::Cell(cell) => self.contains(cell),
            HlodGroupCell::Parent(cell) => self.parents && self.contains_position(cell),
        }
    }

    fn contains_position(self, position: [i128; 2]) -> bool {
        self.rectangle.is_none_or(|[min, max]| {
            (0..2).all(|axis| (min[axis]..=max[axis]).contains(&position[axis]))
        })
    }
}

fn parent(cell: [i128; 2]) -> [i128; 2] {
    cell.map(|axis| axis.div_euclid(2))
}

/// Payload I/O grant shared by the page and effective asset inputs of this reconciliation.
/// Catalog-only packed fingerprints charge zero. Index and manifest metadata are separate.
#[derive(Debug)]
pub struct HlodReadBudget {
    capacity: u64,
    remaining: u64,
}

impl HlodReadBudget {
    pub fn new(bytes: u64) -> Self {
        Self {
            capacity: bytes,
            remaining: bytes,
        }
    }

    pub fn used_bytes(&self) -> u64 {
        self.capacity - self.remaining
    }

    pub fn fingerprint(&mut self, vfs: &Vfs, key: &str) -> Result<ResourceFingerprint, WorldError> {
        let read = match vfs.resource_fingerprint(key, self.remaining) {
            Ok(read) => read,
            Err(error) => {
                if error.kind() == io::ErrorKind::InvalidInput
                    && let Ok(bytes) = vfs.resource_len(key)
                    && bytes > self.remaining
                {
                    return Err(self.denied(key, bytes));
                }
                return Err(resource_io(key, error));
            }
        };
        self.charge(key, read.payload_bytes_read)?;
        Ok(read.fingerprint)
    }

    fn page_fingerprint(
        &mut self,
        pages: &PlacementPages,
        id: PlacementPageId,
    ) -> Result<ResourceFingerprint, WorldError> {
        let read = pages.page_fingerprint(id, self.remaining)?;
        self.charge(&pages.page_key(id), read.payload_bytes_read)?;
        Ok(read.fingerprint)
    }

    fn charge(&mut self, key: &str, bytes: u64) -> Result<(), WorldError> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or_else(|| self.denied(key, bytes))?;
        Ok(())
    }

    fn denied(&self, key: &str, bytes: u64) -> WorldError {
        WorldError::ReadGrant {
            key: key.to_owned(),
            required_bytes: bytes,
            available_bytes: self.remaining,
        }
    }
}

/// Identity issued by the owner before starting work. A new request sequence is required
/// for every target, policy, or recipe change, even within the same source generation.
/// Use a unique monotonically advancing sequence per live owner, including cold requests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HlodRequest {
    pub source_generation: u64,
    pub sequence: u64,
}

/// The owning editor supplies resident rows, or a lossless batch of changes since the
/// recorded predecessor and the complete current resident scene. Edits keep their record ID.
/// Use a new snapshot when the editor's world geometry records change.
pub enum HlodResidentPlacements<'a> {
    Snapshot(&'a SpaceScene),
    Edited {
        current: &'a SpaceScene,
        predecessor: HlodRequest,
        edits: &'a [HlodPlacementEdit<'a>],
    },
}

pub struct HlodPlacementEdit<'a> {
    pub before: Option<&'a Placement>,
    pub after: Option<&'a Placement>,
}

/// A change in current dependency coverage. A missing fingerprint withdraws the group.
#[derive(Debug)]
pub struct HlodGroupChange {
    pub id: HlodGroupId,
    pub fingerprint: Option<[u8; 32]>,
    pub placements_changed: bool,
    pub changed_bases: BTreeSet<String>,
}

/// Verified inputs for one world, space and scope. This index establishes which build
/// inputs are current. It carries no proof that a compiled representation exists or is ready.
pub struct HlodPlacementIndex {
    world: String,
    space: String,
    scope: HlodScope,
    request: HlodRequest,
    pages: Option<BTreeMap<[i128; 2], Vec<PageReceipt>>>,
    cells: BTreeMap<[i128; 2], CellPlacements>,
    bases: BTreeMap<String, [u8; 32]>,
    groups: BTreeMap<HlodGroupCell, [u8; 32]>,
}

impl HlodPlacementIndex {
    pub fn request(&self) -> HlodRequest {
        self.request
    }

    pub fn group_fingerprint(&self, id: &HlodGroupId) -> Option<[u8; 32]> {
        if self.world != id.world || self.space != id.space {
            return None;
        }
        self.groups.get(&id.cell).copied()
    }
}

#[derive(PartialEq, Eq)]
struct PageReceipt {
    id: PlacementPageId,
    rows: usize,
    fingerprint: ResourceFingerprint,
    validation: [u8; 32],
}

#[derive(Clone)]
struct CellPlacements {
    fingerprint: [u8; 32],
    bases: BTreeSet<String>,
    ids: Arc<[Box<str>]>,
}

impl CellPlacements {
    fn read(placements: Vec<&Placement>) -> Result<Option<Self>, WorldError> {
        let mut cell = CellRows::default();
        for placement in placements {
            cell.push(placement);
        }
        cell.finish()
    }
}

#[derive(Default)]
struct CellRows {
    placements: Vec<(String, [u8; 32])>,
    bases: BTreeSet<String>,
}

impl CellRows {
    fn push(&mut self, placement: &Placement) {
        let mut hash = blake3::Hasher::new();
        hash.update(b"mundus-world:hlod-placement\0");
        hash_string(&mut hash, &placement.base);
        for value in placement
            .pose
            .translation
            .into_iter()
            .chain(placement.pose.rotation)
        {
            hash.update(&value.to_bits().to_le_bytes());
        }
        hash.update(&[match placement.marker {
            None => 0,
            Some(PlacementMarker::Inspectable) => 1,
        }]);
        self.placements
            .push((placement.id.clone(), *hash.finalize().as_bytes()));
        if !self.bases.contains(&placement.base) {
            self.bases.insert(placement.base.clone());
        }
    }

    fn finish(self) -> Result<Option<CellPlacements>, WorldError> {
        let Self {
            mut placements,
            bases,
        } = self;
        if placements.is_empty() {
            return Ok(None);
        }
        placements.sort_unstable_by(|first, second| first.0.cmp(&second.0));
        let mut ids = Vec::<Box<str>>::with_capacity(placements.len());
        let mut hash = blake3::Hasher::new();
        hash.update(b"mundus-world:hlod-placements\0");
        for (id, fingerprint) in placements {
            if ids
                .last()
                .is_some_and(|previous| previous.as_ref() == id.as_str())
            {
                return Err(invalid(format!(
                    "duplicate placement ID in HLOD cell: {id}"
                )));
            }
            hash_string(&mut hash, &id);
            hash.update(&fingerprint);
            ids.push(id.into_boxed_str());
        }
        Ok(Some(CellPlacements {
            fingerprint: *hash.finalize().as_bytes(),
            bases,
            ids: ids.into(),
        }))
    }
}

fn hash_string(hash: &mut blake3::Hasher, value: &str) {
    hash.update(&(value.len() as u64).to_le_bytes());
    hash.update(value.as_bytes());
}

/// A computed change set. The owner checks the live request and predecessor after
/// completing any asynchronous work and before advancing the current input index.
/// A generation covers the effective world records, source mounts and editor edits.
pub struct HlodPlan {
    predecessor: Option<(HlodRequest, HlodScope)>,
    index: HlodPlacementIndex,
    changes: Vec<HlodGroupChange>,
    decoded_pages: usize,
}

impl HlodPlan {
    /// Compare metadata for the selected sparse cells, then decode one changed cell at a
    /// time. A cached placement signature is reusable only with the same winning bodies.
    /// `base_fingerprint` resolves the effective records and payloads used by the recipe.
    /// Packed sources are immutable snapshots. Loose sources need the caller's current
    /// generation to account for writes while reconciliation is in progress.
    pub fn for_pages(
        pages: &PlacementPages,
        scope: HlodScope,
        request: HlodRequest,
        previous: Option<&HlodPlacementIndex>,
        budget: &mut HlodReadBudget,
        base_fingerprint: impl FnMut(&str, &mut HlodReadBudget) -> Result<[u8; 32], WorldError>,
    ) -> Result<Self, WorldError> {
        match HlodPageIngestion::new(pages, scope, request, previous, u64::MAX, base_fingerprint)?
            .advance(budget)?
        {
            HlodPageProgress::Complete(plan) => Ok(plan),
            HlodPageProgress::Deferred {
                key,
                required_bytes,
                ..
            } => Err(budget.denied(&key, required_bytes)),
        }
    }

    pub fn for_resident(
        world: &WorldIndex,
        source: HlodResidentPlacements<'_>,
        scope: HlodScope,
        request: HlodRequest,
        previous: Option<&HlodPlacementIndex>,
        budget: &mut HlodReadBudget,
        mut base_fingerprint: impl FnMut(&str, &mut HlodReadBudget) -> Result<[u8; 32], WorldError>,
    ) -> Result<Self, WorldError> {
        let (current, edited_cells) = match source {
            HlodResidentPlacements::Snapshot(scene) => (scene, None),
            HlodResidentPlacements::Edited {
                current,
                predecessor,
                edits,
            } => {
                let Some(index) = previous else {
                    return Err(invalid("resident HLOD edits need a predecessor"));
                };
                if index.request != predecessor || index.pages.is_some() || index.scope != scope {
                    return Err(invalid("resident HLOD edit predecessor changed"));
                }
                (current, Some(edited_cells(edits)?))
            }
        };
        let space = world.require_space(&current.space)?;
        let mut index = new_index(&world.id, &current.space, scope, request, previous)?;
        if let (Some(edited), Some(old)) = (&edited_cells, previous) {
            index.cells = old.cells.clone();
            index.cells.retain(|cell, _| !edited.contains(cell));
        }
        let geometry = world.geometry_lookup();
        let mut placements = BTreeMap::<_, Vec<_>>::new();
        for placement in &current.placements {
            let cell = placement_cell(placement);
            if scope.contains(cell)
                && edited_cells
                    .as_ref()
                    .is_none_or(|cells| cells.contains(&cell))
            {
                validate_id(&placement.id)?;
                placement.bounds_in_space(
                    space,
                    |id| geometry.base(world, id),
                    |id| geometry.mesh(world, id),
                )?;
                placements.entry(cell).or_default().push(placement);
            }
        }
        for (cell, rows) in placements {
            if let Some(inputs) = CellPlacements::read(rows)? {
                index.cells.insert(cell, inputs);
            }
        }
        validate_placement_ids(&index, previous)?;
        for base in required_bases(&index) {
            index
                .bases
                .insert(base.clone(), base_fingerprint(&base, budget)?);
        }
        Ok(finish(index, previous, 0))
    }

    pub fn predecessor(&self) -> Option<HlodRequest> {
        self.predecessor.map(|(request, _)| request)
    }

    pub fn request(&self) -> HlodRequest {
        self.index.request
    }

    pub fn changes(&self) -> &[HlodGroupChange] {
        &self.changes
    }

    pub fn decoded_pages(&self) -> usize {
        self.decoded_pages
    }

    pub fn accept(
        self,
        current_request: HlodRequest,
        current_index: Option<&HlodPlacementIndex>,
    ) -> Option<HlodPlacementIndex> {
        let matching_index = current_index.is_none_or(|current| {
            current.world == self.index.world && current.space == self.index.space
        });
        (matching_index
            && current_request == self.index.request
            && current_index.map(|current| (current.request, current.scope)) == self.predecessor)
            .then_some(self.index)
    }
}

/// Resumable ingestion for one source snapshot. A deferred window retains verified
/// cells and at most one changed cell's row fingerprints. Only completion yields a plan.
pub struct HlodPageIngestion<'a, F> {
    pages: &'a PlacementPages,
    previous: Option<&'a HlodPlacementIndex>,
    previous_is_live: bool,
    index: HlodPlacementIndex,
    pending_cells: btree_map::IntoIter<[i128; 2], Vec<PageReceipt>>,
    active: Option<ActiveCell>,
    pending_bases: Option<Peekable<btree_set::IntoIter<String>>>,
    max_cell_input_bytes: u64,
    base_fingerprint: F,
    decoded_pages: usize,
}

pub enum HlodPageProgress<'a, F> {
    Complete(HlodPlan),
    Deferred {
        ingestion: HlodPageIngestion<'a, F>,
        key: String,
        required_bytes: u64,
        /// This read cannot run even at the start of a window of the same size.
        exceeds_window: bool,
    },
}

struct ActiveCell {
    cell: [i128; 2],
    receipts: Vec<PageReceipt>,
    cursor: usize,
    cached: Option<CellPlacements>,
    placements: CellRows,
}

impl<'a, F> HlodPageIngestion<'a, F>
where
    F: FnMut(&str, &mut HlodReadBudget) -> Result<[u8; 32], WorldError>,
{
    /// Pin the source and dependency resolver for all windows of this request.
    /// `max_cell_input_bytes` caps combined cold page bytes admitted into the one
    /// in-progress cell, independently of the read grant for any single window.
    /// This is the caller's staging policy, measured in source bytes. A larger cell
    /// requires a larger grant or fallback. The record format has no such limit.
    /// A resolver that uses several charged reads for one base can keep its own
    /// partial work in the closure until it returns that base's fingerprint.
    pub fn new(
        pages: &'a PlacementPages,
        scope: HlodScope,
        request: HlodRequest,
        previous: Option<&'a HlodPlacementIndex>,
        max_cell_input_bytes: u64,
        base_fingerprint: F,
    ) -> Result<Self, WorldError> {
        let (_, world) = pages.source();
        let mut index = new_index(&world.id, &pages.space().id, scope, request, previous)?;
        index.pages = Some(BTreeMap::new());
        Ok(Self {
            pages,
            previous,
            previous_is_live: true,
            index,
            pending_cells: page_receipts(pages, scope)?.into_iter(),
            active: None,
            pending_bases: None,
            max_cell_input_bytes,
            base_fingerprint,
            decoded_pages: 0,
        })
    }

    pub fn advance(
        mut self,
        budget: &mut HlodReadBudget,
    ) -> Result<HlodPageProgress<'a, F>, WorldError> {
        match self.ingest(budget) {
            Ok(()) => {
                let mut plan = finish(self.index, self.previous, self.decoded_pages);
                if !self.previous_is_live {
                    plan.predecessor = None;
                }
                Ok(HlodPageProgress::Complete(plan))
            }
            Err(WorldError::ReadGrant {
                key,
                required_bytes,
                ..
            }) => Ok(HlodPageProgress::Deferred {
                ingestion: self,
                key,
                required_bytes,
                exceeds_window: required_bytes > budget.capacity,
            }),
            Err(error) => Err(error),
        }
    }

    fn ingest(&mut self, budget: &mut HlodReadBudget) -> Result<(), WorldError> {
        loop {
            if self.active.is_none() {
                let Some((cell, receipts)) = self.pending_cells.next() else {
                    break;
                };
                let cached = self.previous.and_then(|old| {
                    if old.pages.as_ref()?.get(&cell) == Some(&receipts) {
                        old.cells.get(&cell).cloned()
                    } else {
                        None
                    }
                });
                if cached.is_none() {
                    let bytes = receipts
                        .iter()
                        .map(|receipt| receipt.fingerprint.len)
                        .try_fold(0u64, u64::checked_add)
                        .ok_or_else(|| invalid("HLOD cell input byte count overflow"))?;
                    if bytes > self.max_cell_input_bytes {
                        return Err(invalid(format!(
                            "HLOD cell {cell:?} needs {bytes} input bytes, cell limit is {}",
                            self.max_cell_input_bytes,
                        )));
                    }
                }
                self.active = Some(ActiveCell {
                    cell,
                    receipts,
                    cursor: 0,
                    cached,
                    placements: CellRows::default(),
                });
            }
            let active = self.active.as_mut().expect("current cell was selected");
            while let Some(receipt) = active.receipts.get(active.cursor) {
                let key = self.pages.page_key(receipt.id);
                if active.cached.is_some() {
                    if budget.page_fingerprint(self.pages, receipt.id)? != receipt.fingerprint {
                        return Err(invalid(format!(
                            "HLOD placement body disagrees with its current index: {key}"
                        )));
                    }
                } else {
                    budget.charge(&key, receipt.fingerprint.len)?;
                    for placement in self.pages.read_page(receipt.id)? {
                        active.placements.push(&placement);
                    }
                    self.decoded_pages += 1;
                }
                active.cursor += 1;
            }
            self.complete_cell()?;
        }

        if self.pending_bases.is_none() {
            validate_placement_ids(&self.index, self.previous)?;
        }
        let pending = self
            .pending_bases
            .get_or_insert_with(|| required_bases(&self.index).into_iter().peekable());
        while let Some(base) = pending.peek() {
            let fingerprint = (self.base_fingerprint)(base, budget)?;
            let base = pending.next().expect("base was available");
            self.index.bases.insert(base, fingerprint);
        }
        Ok(())
    }

    fn complete_cell(&mut self) -> Result<(), WorldError> {
        let active = self.active.take().expect("current cell is complete");
        let placements = match active.cached {
            Some(cached) => Some(cached),
            None => active.placements.finish()?,
        };
        if let Some(placements) = placements {
            self.index.cells.insert(active.cell, placements);
        }
        self.index
            .pages
            .as_mut()
            .expect("packed index retains verified page receipts")
            .insert(active.cell, active.receipts);
        Ok(())
    }
}

fn page_receipts(
    pages: &PlacementPages,
    scope: HlodScope,
) -> Result<BTreeMap<[i128; 2], Vec<PageReceipt>>, WorldError> {
    let (_, world) = pages.source();
    let geometry = world.geometry_lookup();
    let mut catalog = BTreeMap::<_, Vec<_>>::new();
    let mut validation = BTreeMap::new();
    for page in pages
        .pages()
        .iter()
        .filter(|page| scope.contains(page.id.cell))
    {
        let digest = blake3::Hash::from_hex(page.payload_digest())
            .map_err(|error| invalid(format!("invalid HLOD placement digest: {error}")))?;
        // Effective geometry and page metadata participate in placement validation even
        // when the placement body is unchanged.
        let mut authority = blake3::Hasher::new();
        hash_bounds(&mut authority, pages.space().bounds);
        hash_bounds(&mut authority, page.bounds);
        authority.update(&(page.placement_count as u64).to_le_bytes());
        for id in &page.bases {
            hash_string(&mut authority, id);
            let signature = match validation.entry(id.as_str()) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(base_bounds_fingerprint(world, &geometry, id)?)
                }
            };
            authority.update(signature.as_bytes());
        }
        catalog.entry(page.id.cell).or_default().push(PageReceipt {
            id: page.id,
            rows: page.placement_count,
            fingerprint: ResourceFingerprint {
                len: page.byte_len(),
                digest: *digest.as_bytes(),
            },
            validation: *authority.finalize().as_bytes(),
        });
    }
    Ok(catalog)
}

fn base_bounds_fingerprint(
    world: &WorldIndex,
    geometry: &GeometryLookup,
    id: &str,
) -> Result<blake3::Hash, WorldError> {
    let base = geometry
        .base(world, id)
        .ok_or_else(|| invalid(format!("unknown HLOD base object {id}")))?;
    let mesh = match &base.geometry {
        BaseGeometry::Primitive { .. } => None,
        BaseGeometry::Mesh { mesh } => {
            let mesh = geometry
                .mesh(world, mesh)
                .ok_or_else(|| invalid(format!("unknown HLOD mesh {mesh}")))?;
            Some((mesh.bounds, mesh.skin))
        }
    };
    let bytes = serde_json::to_vec(&(&base.geometry, mesh)).map_err(|source| WorldError::Json {
        record: "HLOD placement bounds inputs",
        source,
    })?;
    Ok(blake3::hash(&bytes))
}

fn edited_cells(edits: &[HlodPlacementEdit<'_>]) -> Result<BTreeSet<[i128; 2]>, WorldError> {
    let mut cells = BTreeSet::new();
    for edit in edits {
        if edit.before.is_none() && edit.after.is_none()
            || edit
                .before
                .zip(edit.after)
                .is_some_and(|(old, new)| old.id != new.id)
        {
            return Err(invalid(
                "HLOD placement edit does not identify one placement",
            ));
        }
        cells.extend(
            edit.before
                .into_iter()
                .chain(edit.after)
                .map(placement_cell),
        );
    }
    Ok(cells)
}

fn hash_bounds(hash: &mut blake3::Hasher, bounds: Bounds) {
    for value in bounds.min.into_iter().chain(bounds.max) {
        hash.update(&value.to_bits().to_le_bytes());
    }
}

fn new_index(
    world: &str,
    space: &str,
    scope: HlodScope,
    request: HlodRequest,
    previous: Option<&HlodPlacementIndex>,
) -> Result<HlodPlacementIndex, WorldError> {
    if previous.is_some_and(|old| old.world != world || old.space != space) {
        return Err(invalid("HLOD index refers to a different world or space"));
    }
    Ok(HlodPlacementIndex {
        world: world.to_owned(),
        space: space.to_owned(),
        scope,
        request,
        pages: None,
        cells: BTreeMap::new(),
        bases: BTreeMap::new(),
        groups: BTreeMap::new(),
    })
}

fn required_bases(index: &HlodPlacementIndex) -> BTreeSet<String> {
    index
        .cells
        .values()
        .flat_map(|cell| cell.bases.iter().cloned())
        .collect()
}

fn validate_placement_ids(
    index: &HlodPlacementIndex,
    previous: Option<&HlodPlacementIndex>,
) -> Result<(), WorldError> {
    // Reusing a subset of a verified set cannot introduce an ID collision.
    if index.cells.len() < 2
        || previous.is_some_and(|old| {
            index.cells.iter().all(|(cell, summary)| {
                old.cells
                    .get(cell)
                    .is_some_and(|previous| Arc::ptr_eq(&summary.ids, &previous.ids))
            })
        })
    {
        return Ok(());
    }

    // Validate exactly the current selected owners. The merge holds one entry per
    // populated cell and compares the full authored IDs without rereading page bodies.
    let mut cells: Vec<_> = index
        .cells
        .iter()
        .map(|(cell, summary)| (cell, summary.ids.iter()))
        .collect();
    let mut pending: BinaryHeap<_> = cells
        .iter_mut()
        .enumerate()
        .filter_map(|(slot, (_, ids))| Some(Reverse((ids.next()?.as_ref(), slot))))
        .collect();
    let mut previous: Option<(&str, usize)> = None;
    while let Some(Reverse((id, slot))) = pending.pop() {
        if let Some((old_id, old_slot)) = previous
            && old_id == id
        {
            return Err(invalid(format!(
                "duplicate placement ID {id} in selected HLOD cells {:?} and {:?}",
                cells[old_slot].0, cells[slot].0,
            )));
        }
        previous = Some((id, slot));
        if let Some(next) = cells[slot].1.next() {
            pending.push(Reverse((next.as_ref(), slot)));
        }
    }
    Ok(())
}

fn finish(
    mut index: HlodPlacementIndex,
    previous: Option<&HlodPlacementIndex>,
    decoded_pages: usize,
) -> HlodPlan {
    index.groups = group_fingerprints(&index);
    let changes = group_changes(&index, previous);
    HlodPlan {
        predecessor: previous.map(|old| (old.request, old.scope)),
        index,
        changes,
        decoded_pages,
    }
}

fn group_fingerprints(index: &HlodPlacementIndex) -> BTreeMap<HlodGroupCell, [u8; 32]> {
    let mut groups = BTreeMap::new();
    let mut parents = BTreeMap::<_, blake3::Hasher>::new();
    for (&cell, placements) in &index.cells {
        let mut hash = blake3::Hasher::new();
        hash.update(b"mundus-world:hlod-cell\0");
        hash.update(&placements.fingerprint);
        for base in &placements.bases {
            hash.update(&index.bases[base]);
        }
        let fingerprint = *hash.finalize().as_bytes();
        groups.insert(HlodGroupCell::Cell(cell), fingerprint);
        if index.scope.parents {
            let hash = parents.entry(parent(cell)).or_insert_with(|| {
                let mut hash = blake3::Hasher::new();
                hash.update(b"mundus-world:hlod-parent\0");
                hash
            });
            for coordinate in cell {
                hash.update(&coordinate.to_le_bytes());
            }
            hash.update(&fingerprint);
        }
    }
    for (cell, hash) in parents {
        groups.insert(HlodGroupCell::Parent(cell), *hash.finalize().as_bytes());
    }
    groups
}

fn group_changes(
    index: &HlodPlacementIndex,
    previous: Option<&HlodPlacementIndex>,
) -> Vec<HlodGroupChange> {
    let groups = index
        .groups
        .keys()
        .chain(previous.into_iter().flat_map(|old| old.groups.keys()))
        .copied()
        .collect::<BTreeSet<_>>();
    let mut changes = BTreeMap::<_, (bool, BTreeSet<String>)>::new();
    for cell in groups {
        let fingerprint = index.groups.get(&cell);
        let old = previous.and_then(|index| index.groups.get(&cell));
        if fingerprint == old {
            continue;
        }
        let (placements_changed, changed_bases) = match cell {
            HlodGroupCell::Cell(cell) => {
                let current = index.cells.get(&cell);
                let before = previous.and_then(|old| old.cells.get(&cell));
                let changed_bases = current
                    .into_iter()
                    .chain(before)
                    .flat_map(|cell| &cell.bases)
                    .filter(|&base| {
                        previous
                            .and_then(|old| old.bases.get(base))
                            .zip(index.bases.get(base))
                            .is_some_and(|(old, new)| old != new)
                    })
                    .cloned()
                    .collect();
                (
                    current.map(|cell| cell.fingerprint) != before.map(|cell| cell.fingerprint),
                    changed_bases,
                )
            }
            HlodGroupCell::Parent(_) => {
                let children = cell
                    .child_cells()
                    .expect("indexed parent coordinates are derived from placement cells");
                let mut placements_changed = false;
                let mut changed_bases = BTreeSet::new();
                for child in children.map(HlodGroupCell::Cell) {
                    if let Some((placements, bases)) = changes.get(&child) {
                        placements_changed |= *placements;
                        changed_bases.extend(bases.iter().cloned());
                    }
                }
                (placements_changed, changed_bases)
            }
        };
        changes.insert(cell, (placements_changed, changed_bases));
    }
    changes
        .into_iter()
        .map(
            |(cell, (placements_changed, changed_bases))| HlodGroupChange {
                id: HlodGroupId {
                    world: index.world.clone(),
                    space: index.space.clone(),
                    cell,
                },
                fingerprint: index.groups.get(&cell).copied(),
                placements_changed,
                changed_bases,
            },
        )
        .collect()
}

#[cfg(test)]
mod tests;
