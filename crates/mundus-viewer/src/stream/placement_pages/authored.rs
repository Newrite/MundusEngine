use super::{PageDescriptor, coverage};
use crate::ModelSlots;
use mundus_world::{Bounds, Placement, PlacementPageId, Space, WorldIndex};
use std::{
    collections::{BTreeMap, BTreeSet},
    mem::size_of,
    sync::Arc,
};

pub(super) struct Catalog {
    pub(super) pages: Vec<Page>,
    by_ordinal: Vec<usize>,
    changed: BTreeSet<usize>,
    pub(super) refresh_resident: BTreeSet<PlacementPageId>,
}

pub(super) struct Page {
    pub(super) descriptor: PageDescriptor,
    pub(super) ordinals: Arc<[usize]>,
}

impl Catalog {
    pub(super) fn new(
        placements: &[Placement],
        space: &Space,
        world: &WorldIndex,
        slots: &ModelSlots,
    ) -> Result<Self, String> {
        let mut cells = BTreeMap::<_, Vec<(PageDescriptor, Vec<usize>)>>::new();
        for (ordinal, placement) in placements.iter().enumerate() {
            let cell = PlacementPageId::cell_for_pose(placement.pose);
            let bounds = bounds(placement, space, world, slots)?;
            let input_bytes = (size_of::<Placement>()
                + placement.id.len()
                + placement.base.len()
                + placement.origin.as_ref().map_or(0, String::len))
                as u64;
            let pages = cells.entry(cell).or_default();
            if let Some((descriptor, ordinals)) = pages.last_mut()
                && ordinals.len() < PlacementPageId::MAX_ROWS
            {
                descriptor.bounds = coverage::union(descriptor.bounds, bounds);
                descriptor.input_bytes += input_bytes;
                ordinals.push(ordinal);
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
                ));
            }
        }
        let mut by_ordinal = vec![0; placements.len()];
        let pages = cells
            .into_values()
            .flatten()
            .enumerate()
            .map(|(index, (descriptor, ordinals))| {
                for &ordinal in &ordinals {
                    by_ordinal[ordinal] = index;
                }
                Page {
                    descriptor,
                    ordinals: ordinals.into(),
                }
            })
            .collect();
        Ok(Self {
            pages,
            by_ordinal,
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
            let mut bounds = page
                .ordinals
                .iter()
                .map(|&ordinal| bounds(&placements[ordinal], space, world, slots));
            let first = bounds.next().expect("authored pages have members")?;
            page.descriptor.bounds = bounds.try_fold(first, |bounds, extent| {
                Ok::<_, String>(coverage::union(bounds, extent?))
            })?;
            page.descriptor.revision = revision;
            refreshed.push(index);
        }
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
