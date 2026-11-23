//! Incremental placement and effective asset inputs for spatial HLOD.

use std::collections::{BTreeMap, BTreeSet};

use mundus_vfs::{ResourceFingerprint, Vfs};

use crate::placement_pages::placement_cell;
use crate::records::GeometryLookup;
use crate::{
    BaseGeometry, Bounds, Placement, PlacementMarker, PlacementPageId, PlacementPages, SpaceScene,
    WorldError, WorldIndex, invalid, resource_io, validate_id,
};

/// A 256 m placement cell or its 512 m parent. Both use signed world X/Z coordinates.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum HlodGroupCell {
    Cell([i128; 2]),
    Parent([i128; 2]),
}

impl HlodGroupCell {
    pub fn for_placement(placement: &Placement) -> Self {
        Self::Cell(placement_cell(placement))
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
    remaining: u64,
    used: u64,
}

impl HlodReadBudget {
    pub fn new(bytes: u64) -> Self {
        Self {
            remaining: bytes,
            used: 0,
        }
    }

    pub fn used_bytes(&self) -> u64 {
        self.used
    }

    pub fn fingerprint(&mut self, vfs: &Vfs, key: &str) -> Result<ResourceFingerprint, WorldError> {
        let read = vfs
            .resource_fingerprint(key, self.remaining)
            .map_err(|error| resource_io(key, error))?;
        self.charge(read.payload_bytes_read)?;
        Ok(read.fingerprint)
    }

    fn charge(&mut self, bytes: u64) -> Result<(), WorldError> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or_else(|| invalid("HLOD input payload read grant exhausted"))?;
        self.used += bytes;
        Ok(())
    }
}

/// The owning editor supplies resident rows, or a lossless batch of changes since the
/// recorded predecessor and the complete current resident scene. Edits keep their record ID.
/// Use a new snapshot when the editor's world geometry records change.
pub enum HlodResidentPlacements<'a> {
    Snapshot(&'a SpaceScene),
    Edited {
        current: &'a SpaceScene,
        predecessor: u64,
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
    generation: u64,
    pages: Option<BTreeMap<[i128; 2], Vec<PageReceipt>>>,
    cells: BTreeMap<[i128; 2], CellPlacements>,
    bases: BTreeMap<String, [u8; 32]>,
    groups: BTreeMap<HlodGroupCell, [u8; 32]>,
}

impl HlodPlacementIndex {
    pub fn generation(&self) -> u64 {
        self.generation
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
    fingerprint: ResourceFingerprint,
    validation: [u8; 32],
}

#[derive(Clone)]
struct CellPlacements {
    fingerprint: [u8; 32],
    bases: BTreeSet<String>,
}

impl CellPlacements {
    fn read<'a>(mut placements: Vec<&'a Placement>) -> Result<Option<CellPlacements>, WorldError> {
        if placements.is_empty() {
            return Ok(None);
        }
        placements.sort_unstable_by(|first, second| first.id.cmp(&second.id));
        let mut previous = None;
        let mut hash = blake3::Hasher::new();
        hash.update(b"mundus-world:hlod-placements\0");
        let mut bases = BTreeSet::new();
        for placement in placements {
            if previous == Some(placement.id.as_str()) {
                return Err(invalid(format!(
                    "duplicate placement ID in HLOD cell: {}",
                    placement.id
                )));
            }
            previous = Some(placement.id.as_str());
            hash_string(&mut hash, &placement.id);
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
            bases.insert(placement.base.clone());
        }
        Ok(Some(CellPlacements {
            fingerprint: *hash.finalize().as_bytes(),
            bases,
        }))
    }
}

fn hash_string(hash: &mut blake3::Hasher, value: &str) {
    hash.update(&(value.len() as u64).to_le_bytes());
    hash.update(value.as_bytes());
}

/// A computed change set. The owner checks the live source and index generations after
/// completing any asynchronous work and before advancing the current input index.
/// A generation covers the effective world records, source mounts and editor edits.
pub struct HlodPlan {
    predecessor: Option<(u64, HlodScope)>,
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
        generation: u64,
        previous: Option<&HlodPlacementIndex>,
        budget: &mut HlodReadBudget,
        base_fingerprint: impl FnMut(&str, &mut HlodReadBudget) -> Result<[u8; 32], WorldError>,
    ) -> Result<Self, WorldError> {
        let (vfs, world) = pages.source();
        let mut index = new_index(&world.id, &pages.space().id, scope, generation, previous)?;
        let catalog = page_receipts(pages, scope)?;

        let mut decoded_pages = 0;
        for (&cell, receipts) in &catalog {
            if let Some(old) = previous
                && old.pages.as_ref().and_then(|pages| pages.get(&cell)) == Some(receipts)
                && let Some(placements) = old.cells.get(&cell)
            {
                for receipt in receipts {
                    let key = pages.page_key(receipt.id);
                    if budget.fingerprint(vfs, &key)? != receipt.fingerprint {
                        return Err(invalid(format!(
                            "HLOD placement body disagrees with its current index: {key}"
                        )));
                    }
                }
                index.cells.insert(cell, placements.clone());
            } else {
                let mut placements = Vec::new();
                for receipt in receipts {
                    budget.charge(receipt.fingerprint.len)?;
                    placements.extend(pages.read_page(receipt.id)?);
                    decoded_pages += 1;
                }
                if let Some(inputs) = CellPlacements::read(placements.iter().collect())? {
                    index.cells.insert(cell, inputs);
                }
            }
        }
        index.pages = Some(catalog);
        finish(index, previous, decoded_pages, budget, base_fingerprint)
    }

    pub fn for_resident(
        world: &WorldIndex,
        source: HlodResidentPlacements<'_>,
        scope: HlodScope,
        generation: u64,
        previous: Option<&HlodPlacementIndex>,
        budget: &mut HlodReadBudget,
        base_fingerprint: impl FnMut(&str, &mut HlodReadBudget) -> Result<[u8; 32], WorldError>,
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
                if index.generation != predecessor || index.pages.is_some() || index.scope != scope
                {
                    return Err(invalid("resident HLOD edit predecessor changed"));
                }
                (current, Some(edited_cells(edits)?))
            }
        };
        let space = world.require_space(&current.space)?;
        let mut index = new_index(&world.id, &current.space, scope, generation, previous)?;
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
        finish(index, previous, 0, budget, base_fingerprint)
    }

    pub fn predecessor(&self) -> Option<u64> {
        self.predecessor.map(|(generation, _)| generation)
    }

    pub fn generation(&self) -> u64 {
        self.index.generation
    }

    pub fn changes(&self) -> &[HlodGroupChange] {
        &self.changes
    }

    pub fn decoded_pages(&self) -> usize {
        self.decoded_pages
    }

    pub fn accept(
        self,
        current_generation: u64,
        current_index: Option<&HlodPlacementIndex>,
    ) -> Option<HlodPlacementIndex> {
        let matching_index = current_index.is_none_or(|current| {
            current.world == self.index.world && current.space == self.index.space
        });
        (matching_index
            && current_generation == self.index.generation
            && current_index.map(|current| (current.generation, current.scope)) == self.predecessor)
            .then_some(self.index)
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
    generation: u64,
    previous: Option<&HlodPlacementIndex>,
) -> Result<HlodPlacementIndex, WorldError> {
    if previous.is_some_and(|old| old.world != world || old.space != space) {
        return Err(invalid("HLOD index refers to a different world or space"));
    }
    Ok(HlodPlacementIndex {
        world: world.to_owned(),
        space: space.to_owned(),
        scope,
        generation,
        pages: None,
        cells: BTreeMap::new(),
        bases: BTreeMap::new(),
        groups: BTreeMap::new(),
    })
}

fn finish(
    mut index: HlodPlacementIndex,
    previous: Option<&HlodPlacementIndex>,
    decoded_pages: usize,
    budget: &mut HlodReadBudget,
    mut base_fingerprint: impl FnMut(&str, &mut HlodReadBudget) -> Result<[u8; 32], WorldError>,
) -> Result<HlodPlan, WorldError> {
    let mut parents = BTreeMap::<_, blake3::Hasher>::new();
    for (&cell, placements) in &index.cells {
        let mut hash = blake3::Hasher::new();
        hash.update(b"mundus-world:hlod-cell\0");
        hash.update(&placements.fingerprint);
        for base in &placements.bases {
            let fingerprint = match index.bases.entry(base.clone()) {
                std::collections::btree_map::Entry::Occupied(current) => current.into_mut(),
                std::collections::btree_map::Entry::Vacant(new) => {
                    new.insert(base_fingerprint(base, budget)?)
                }
            };
            hash.update(fingerprint);
        }
        let fingerprint = *hash.finalize().as_bytes();
        index.groups.insert(HlodGroupCell::Cell(cell), fingerprint);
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
        index
            .groups
            .insert(HlodGroupCell::Parent(cell), *hash.finalize().as_bytes());
    }
    let changes = group_changes(&index, previous);
    Ok(HlodPlan {
        predecessor: previous.map(|old| (old.generation, old.scope)),
        index,
        changes,
        decoded_pages,
    })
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
            HlodGroupCell::Parent(cell) => {
                let changed_children = [0, 1].into_iter().flat_map(|x| {
                    [0, 1]
                        .into_iter()
                        .map(move |z| HlodGroupCell::Cell([cell[0] * 2 + x, cell[1] * 2 + z]))
                });
                let mut placements_changed = false;
                let mut changed_bases = BTreeSet::new();
                for child in changed_children {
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
