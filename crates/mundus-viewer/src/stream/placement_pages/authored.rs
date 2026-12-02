use super::PageDescriptor;
use crate::ModelSlots;
use mundus_world::hlod::{HlodLevel, HlodNode, donors::geometry::GroupPlacementBases};
use mundus_world::{Bounds, Placement, PlacementPageId, Space, WorldIndex};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    mem::size_of,
    sync::Arc,
};

pub(super) struct Catalog {
    pub(super) pages: Vec<Page>,
    by_ordinal: Vec<usize>,
    by_base: BTreeMap<usize, Vec<usize>>,
    forest_ids: String,
    forest_ordinals: Box<[ForestOrdinal]>,
    forest_bases: Option<Arc<GroupPlacementBases>>,
    pub(super) root_revision: u64,
    pub(super) publication_revision: u64,
    changed: BTreeSet<usize>,
    pub(super) refresh_resident: BTreeSet<PlacementPageId>,
    pub(super) rebuild_surfaces: BTreeSet<PlacementPageId>,
}

struct ForestOrdinal {
    id_offset: usize,
    ordinal: usize,
}

pub(super) struct Page {
    pub(super) descriptor: PageDescriptor,
    pub(super) ordinals: Arc<[usize]>,
    root_bounds: Vec<(HlodNode, Bounds)>,
}

fn include_root(roots: &mut BTreeMap<HlodNode, Bounds>, root: HlodNode, bounds: Bounds) {
    roots
        .entry(root)
        .and_modify(|current| *current = current.union(bounds))
        .or_insert(bounds);
}

fn includes_forest(bases: Option<&GroupPlacementBases>, placement: &Placement) -> bool {
    placement.marker.is_none() && bases.is_some_and(|bases| bases.contains(&placement.base))
}

impl Catalog {
    pub(super) fn new(
        placements: &[Placement],
        space: &Space,
        world: &WorldIndex,
        slots: &ModelSlots,
        forest_bases: Option<Arc<GroupPlacementBases>>,
    ) -> Result<Self, String> {
        let mut cells = BTreeMap::<_, Vec<(PageDescriptor, Vec<usize>, Option<Bounds>)>>::new();
        let mut forest_ordinals = Vec::new();
        let mut forest_id_bytes = 0usize;
        for (ordinal, placement) in placements.iter().enumerate() {
            let cell = PlacementPageId::cell_for_pose(placement.pose);
            let bounds = bounds(placement, space, world, slots)?;
            let forest = includes_forest(forest_bases.as_deref(), placement);
            if forest {
                forest_ordinals.push(ForestOrdinal {
                    id_offset: 0,
                    ordinal,
                });
                forest_id_bytes = forest_id_bytes
                    .checked_add(placement.id.len())
                    .ok_or("authored forest IDs exceed addressable memory")?;
            }
            let input_bytes = (size_of::<Placement>()
                + placement.id.len()
                + placement.base.len()
                + placement.origin.as_ref().map_or(0, String::len))
                as u64;
            let pages = cells.entry(cell).or_default();
            if let Some((descriptor, ordinals, forest_bounds)) = pages.last_mut()
                && ordinals.len() < PlacementPageId::MAX_ROWS
            {
                descriptor.bounds = descriptor.bounds.union(bounds);
                descriptor.input_bytes += input_bytes;
                ordinals.push(ordinal);
                if forest {
                    *forest_bounds = Some(forest_bounds.map_or(bounds, |old| old.union(bounds)));
                }
            } else {
                pages.push((
                    PageDescriptor {
                        id: PlacementPageId {
                            cell,
                            shard: pages.len() as u64,
                        },
                        bounds,
                        input_bytes,
                        revision: 0,
                    },
                    vec![ordinal],
                    forest.then_some(bounds),
                ));
            }
        }
        let mut by_ordinal = vec![0; placements.len()];
        let mut by_base = BTreeMap::<_, Vec<_>>::new();
        let pages = cells
            .into_values()
            .flatten()
            .enumerate()
            .map(|(index, (descriptor, ordinals, forest_bounds))| {
                for &ordinal in &ordinals {
                    by_ordinal[ordinal] = index;
                    if slots.track_record_surfaces
                        && let Some(&base) = slots.bases.get(&placements[ordinal].base)
                    {
                        let pages = by_base.entry(base).or_default();
                        if pages.last() != Some(&index) {
                            pages.push(index);
                        }
                    }
                }
                let root_bounds = if let Some(bounds) = forest_bounds {
                    let root = HlodNode::new(
                        HlodLevel::Cell1024,
                        descriptor.id.cell.map(|axis| axis.div_euclid(4)),
                    )
                    .map_err(|error| error.to_string())?;
                    vec![(root, bounds)]
                } else {
                    Vec::new()
                };
                Ok(Page {
                    descriptor,
                    ordinals: ordinals.into(),
                    root_bounds,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        forest_ordinals
            .sort_unstable_by(|a, b| placements[a.ordinal].id.cmp(&placements[b.ordinal].id));
        let mut forest_ids = String::new();
        forest_ids
            .try_reserve_exact(forest_id_bytes)
            .map_err(|error| error.to_string())?;
        for row in &mut forest_ordinals {
            row.id_offset = forest_ids.len();
            forest_ids.push_str(&placements[row.ordinal].id);
        }
        Ok(Self {
            pages,
            by_ordinal,
            by_base,
            forest_ids,
            forest_ordinals: forest_ordinals.into_boxed_slice(),
            forest_bases,
            root_revision: 0,
            publication_revision: 0,
            changed: BTreeSet::new(),
            refresh_resident: BTreeSet::new(),
            rebuild_surfaces: BTreeSet::new(),
        })
    }

    pub(super) fn mark_changed(&mut self, ordinal: usize) {
        self.changed.insert(self.by_ordinal[ordinal]);
    }

    pub(super) fn surface_pages(&self, bases: &BTreeSet<usize>) -> BTreeSet<usize> {
        bases
            .iter()
            .filter_map(|base| self.by_base.get(base))
            .flatten()
            .copied()
            .collect()
    }

    pub(super) fn uses_record_surfaces(&self, bases: &BTreeSet<usize>) -> bool {
        bases.iter().any(|base| self.by_base.contains_key(base))
    }

    /// Keep the authored ordinals and batch membership stable on a pose edit.
    /// Coverage follows the new geometry even if it crosses a cell boundary.
    pub(super) fn refresh(
        &mut self,
        placements: &[Placement],
        space: &Space,
        world: &WorldIndex,
        slots: &ModelSlots,
        revision: u64,
    ) -> Result<Vec<usize>, String> {
        let mut changed = std::mem::take(&mut self.changed);
        // Revision-only callers do not identify an ordinal.
        if changed.is_empty() {
            changed.extend(0..self.pages.len());
        }
        let mut refreshed = Vec::with_capacity(changed.len());
        for index in changed {
            let page = &mut self.pages[index];
            let mut roots = BTreeMap::new();
            let mut page_bounds: Option<Bounds> = None;
            for &ordinal in page.ordinals.iter() {
                let placement = &placements[ordinal];
                let extent = bounds(placement, space, world, slots)?;
                page_bounds = Some(page_bounds.map_or(extent, |old| old.union(extent)));
                if includes_forest(self.forest_bases.as_deref(), placement) {
                    let [x, _, z] = placement.pose.translation;
                    let root = HlodNode::from_world_xz(HlodLevel::Cell1024, [x, z])
                        .map_err(|error| error.to_string())?;
                    include_root(&mut roots, root, extent);
                }
            }
            page.descriptor.bounds = page_bounds.expect("authored pages have members");
            page.root_bounds = roots.into_iter().collect();
            page.descriptor.revision = revision;
            refreshed.push(index);
        }
        self.root_revision = revision;
        Ok(refreshed)
    }

    pub(super) fn page(&self, id: PlacementPageId) -> Option<&Page> {
        let index = self
            .pages
            .binary_search_by_key(&id, |page| page.descriptor.id)
            .ok()?;
        Some(&self.pages[index])
    }

    pub(super) fn page_of(&self, ordinal: usize) -> Option<&Page> {
        self.pages.get(*self.by_ordinal.get(ordinal)?)
    }

    /// Resolve authenticated packet members to ordinals in the retained authored scene.
    pub(super) fn forest_ordinal(&self, id: &str) -> Option<usize> {
        let rows = &self.forest_ordinals;
        let mut start = 0;
        let mut end = rows.len();
        while start < end {
            let middle = start + (end - start) / 2;
            let row = &rows[middle];
            // Sorted IDs are UTF-8 slices delimited by consecutive offsets.
            let next_offset = rows
                .get(middle + 1)
                .map_or(self.forest_ids.len(), |next| next.id_offset);
            match self.forest_ids[row.id_offset..next_offset].cmp(id) {
                Ordering::Less => start = middle + 1,
                Ordering::Equal => return Some(row.ordinal),
                Ordering::Greater => end = middle,
            }
        }
        None
    }

    /// Locate the pages for a donor roster. The caller still verifies the
    /// canonical base and pose against the currently published draw.
    pub(super) fn pages_matching_ids<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Option<Vec<(PlacementPageId, usize)>> {
        let mut candidates = BTreeSet::new();
        for id in ids {
            candidates.insert(self.by_ordinal[self.forest_ordinal(id)?]);
        }
        Some(
            candidates
                .into_iter()
                .map(|index| {
                    let page = &self.pages[index];
                    (page.descriptor.id, page.ordinals.len())
                })
                .collect(),
        )
    }

    pub(super) fn root_bounds(&self) -> BTreeMap<HlodNode, Bounds> {
        let mut roots = BTreeMap::new();
        for page in &self.pages {
            for &(root, bounds) in &page.root_bounds {
                include_root(&mut roots, root, bounds);
            }
        }
        roots
    }
}

fn bounds(
    placement: &Placement,
    space: &Space,
    world: &WorldIndex,
    slots: &ModelSlots,
) -> Result<Bounds, String> {
    placement
        .bounds_in_space(
            space,
            |base| {
                slots
                    .bases
                    .get(base)
                    .map(|&index| &world.base_objects[index])
            },
            |mesh| slots.meshes.get(mesh).map(|&index| &world.meshes[index]),
        )
        .map_err(|error| error.to_string())
}
