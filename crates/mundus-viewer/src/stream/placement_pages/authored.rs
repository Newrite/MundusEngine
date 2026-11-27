use super::{PageDescriptor, coverage};
use crate::ModelSlots;
use mundus_world::hlod::{HlodLevel, HlodNode, donors::geometry::GroupPlacementBases};
use mundus_world::{Bounds, Placement, PlacementPageId, Space, WorldIndex};
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
    mem::size_of,
    sync::Arc,
};

pub(super) struct Catalog {
    pub(super) pages: Vec<Page>,
    by_ordinal: Vec<usize>,
    by_id_hash: Vec<(u64, usize)>,
    forest_bases: Option<Arc<GroupPlacementBases>>,
    pub(super) root_revision: u64,
    changed: BTreeSet<usize>,
    pub(super) refresh_resident: BTreeSet<PlacementPageId>,
}

pub(super) struct Page {
    pub(super) descriptor: PageDescriptor,
    pub(super) ordinals: Arc<[usize]>,
    root_bounds: Vec<(HlodNode, Bounds)>,
}

fn placement_id_hash(id: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    id.hash(&mut hash);
    hash.finish()
}

fn include_root(roots: &mut BTreeMap<HlodNode, Bounds>, root: HlodNode, bounds: Bounds) {
    roots
        .entry(root)
        .and_modify(|current| *current = coverage::union(*current, bounds))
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
        for (ordinal, placement) in placements.iter().enumerate() {
            let cell = PlacementPageId::cell_for_pose(placement.pose);
            let bounds = bounds(placement, space, world, slots)?;
            let forest = includes_forest(forest_bases.as_deref(), placement);
            let input_bytes = (size_of::<Placement>()
                + placement.id.len()
                + placement.base.len()
                + placement.origin.as_ref().map_or(0, String::len))
                as u64;
            let pages = cells.entry(cell).or_default();
            if let Some((descriptor, ordinals, forest_bounds)) = pages.last_mut()
                && ordinals.len() < PlacementPageId::MAX_ROWS
            {
                descriptor.bounds = coverage::union(descriptor.bounds, bounds);
                descriptor.input_bytes += input_bytes;
                ordinals.push(ordinal);
                if forest {
                    *forest_bounds =
                        Some(forest_bounds.map_or(bounds, |old| coverage::union(old, bounds)));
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
        let pages = cells
            .into_values()
            .flatten()
            .enumerate()
            .map(|(index, (descriptor, ordinals, forest_bounds))| {
                for &ordinal in &ordinals {
                    by_ordinal[ordinal] = index;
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
        let mut by_id_hash: Vec<_> = placements
            .iter()
            .zip(&by_ordinal)
            .filter(|(placement, _)| includes_forest(forest_bases.as_deref(), placement))
            .map(|(placement, &page)| (placement_id_hash(&placement.id), page))
            .collect();
        by_id_hash.sort_unstable();
        by_id_hash.dedup();
        Ok(Self {
            pages,
            by_ordinal,
            by_id_hash,
            forest_bases,
            root_revision: 0,
            changed: BTreeSet::new(),
            refresh_resident: BTreeSet::new(),
        })
    }

    pub(super) fn mark_changed(&mut self, ordinal: usize) {
        self.changed.insert(self.by_ordinal[ordinal]);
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
            let mut page_bounds = None;
            for &ordinal in page.ordinals.iter() {
                let placement = &placements[ordinal];
                let extent = bounds(placement, space, world, slots)?;
                page_bounds = Some(page_bounds.map_or(extent, |old| coverage::union(old, extent)));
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

    /// Hashed IDs only narrow the page search. Exact ID/base/pose verification
    /// happens against each published draw's authoritative record.
    pub(super) fn pages_matching_ids<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Option<Vec<(PlacementPageId, usize)>> {
        let mut candidates = BTreeSet::new();
        for id in ids {
            let hash = placement_id_hash(id);
            let start = self.by_id_hash.partition_point(|&(key, _)| key < hash);
            let end = self.by_id_hash.partition_point(|&(key, _)| key <= hash);
            if start == end {
                return None;
            }
            candidates.extend(self.by_id_hash[start..end].iter().map(|&(_, page)| page));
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
