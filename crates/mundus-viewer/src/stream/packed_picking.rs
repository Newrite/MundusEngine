//! Pick tag ranges for the installed Records Editor's resident draw sets.

use std::collections::{BTreeMap, BTreeSet};

use mundus_world::{Placement, PlacementPageId};

// The two highest tags are spatial roles outside the packed placement rows.
pub(super) const PREVIEW_TAG: u32 = u32::MAX;
pub(crate) const TERRAIN_PICK_TAG: u32 = PREVIEW_TAG - 1;
const PAGE_CAPACITY: u32 = TERRAIN_PICK_TAG - 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Section {
    pub(super) page: PlacementPageId,
    pub(super) donor: bool,
}

/// Active draw sections have disjoint ranges. Evicted ranges can be reused
/// because readbacks hold the publication revision in their pick context.
pub(super) struct PageSections {
    active: BTreeMap<u32, (u32, Section)>,
    free: BTreeMap<u32, u32>,
    free_by_size: BTreeSet<(u32, u32)>,
}

impl Default for PageSections {
    fn default() -> Self {
        Self {
            active: BTreeMap::new(),
            free: BTreeMap::from([(0, PAGE_CAPACITY)]),
            free_by_size: BTreeSet::from([(PAGE_CAPACITY, 0)]),
        }
    }
}

impl PageSections {
    pub(super) fn allocate(&mut self, section: Section, count: usize) -> Option<u32> {
        let count = u32::try_from(count).ok().filter(|&count| count > 0)?;
        let &(capacity, start) = self.free_by_size.range((count, 0)..).next()?;
        self.remove_free(start, capacity);
        let end = start + count;
        if capacity > count {
            self.insert_free(end, capacity - count);
        }
        self.active.insert(start, (end, section));
        Some(start)
    }

    pub(super) fn release(&mut self, first: u32) {
        let Some((mut end, _)) = self.active.remove(&first) else {
            return;
        };
        let mut start = first;
        if let Some((&previous, &capacity)) = self.free.range(..start).next_back()
            && previous + capacity == start
        {
            self.remove_free(previous, capacity);
            start = previous;
        }
        if let Some(&next_capacity) = self.free.get(&end) {
            self.remove_free(end, next_capacity);
            end += next_capacity;
        }
        self.insert_free(start, end - start);
    }

    pub(super) fn locate(&self, ordinal: u32) -> Option<Section> {
        let (_, &(end, section)) = self.active.range(..=ordinal).next_back()?;
        (ordinal < end).then_some(section)
    }

    fn remove_free(&mut self, start: u32, capacity: u32) {
        self.free.remove(&start);
        self.free_by_size.remove(&(capacity, start));
    }

    fn insert_free(&mut self, start: u32, capacity: u32) {
        self.free.insert(start, capacity);
        self.free_by_size.insert((capacity, start));
    }
}

pub(super) struct Rows {
    first: u32,
    ids: Box<[Box<str>]>,
    by_id: Box<[u32]>,
}

impl Rows {
    pub(super) fn new(first: u32, records: &[Placement]) -> Option<Self> {
        let count = u32::try_from(records.len()).ok()?;
        let end = first.checked_add(count)?;
        // The singleton preview is built through the same placement draw path.
        if end > PAGE_CAPACITY && (first, count) != (PREVIEW_TAG - 1, 1) {
            return None;
        }
        let mut by_id: Vec<_> = (0..count).collect();
        by_id.sort_unstable_by(|&a, &b| records[a as usize].id.cmp(&records[b as usize].id));
        Some(Self {
            first,
            ids: records
                .iter()
                .map(|placement| Box::from(placement.id.as_str()))
                .collect(),
            by_id: by_id.into_boxed_slice(),
        })
    }

    pub(super) fn tag(&self, row: usize) -> Option<u32> {
        if row >= self.ids.len() {
            return None;
        }
        self.first
            .checked_add(u32::try_from(row).ok()?)?
            .checked_add(1)
    }

    pub(super) fn first(&self) -> u32 {
        self.first
    }

    pub(super) fn id(&self, ordinal: u32) -> Option<&str> {
        let row = usize::try_from(ordinal.checked_sub(self.first)?).ok()?;
        self.ids.get(row).map(Box::as_ref)
    }

    pub(super) fn find(&self, id: &str) -> Option<usize> {
        let index = self
            .by_id
            .binary_search_by(|&row| self.ids[row as usize].as_ref().cmp(id))
            .ok()?;
        Some(self.by_id[index] as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_sections_recycle_tags_independently_of_the_canonical_room_size() {
        let page = PlacementPageId {
            cell: [0, 0],
            shard: 0,
        };
        let primary = Section { page, donor: false };
        let donor = Section { page, donor: true };
        let mut sections = PageSections::default();
        let first = sections.allocate(primary, 2).unwrap();
        let second = sections.allocate(donor, 3).unwrap();
        assert_eq!((first, second), (0, 2));
        assert_eq!(sections.locate(1), Some(primary));
        assert_eq!(sections.locate(2), Some(donor));
        assert_eq!(sections.locate(5), None);
        sections.release(first);
        assert_eq!(sections.locate(1), None);
        assert_eq!(sections.locate(2), Some(donor));
        assert_eq!(sections.allocate(primary, 2), Some(first));
        sections.release(second);
        sections.release(first);
        assert_eq!(sections.allocate(primary, PAGE_CAPACITY as usize), Some(0));
        assert_eq!(sections.locate(TERRAIN_PICK_TAG - 2), Some(primary));
        assert_eq!(sections.locate(TERRAIN_PICK_TAG - 1), None);
        assert_eq!(sections.locate(PREVIEW_TAG - 1), None);
        assert_eq!(sections.allocate(donor, 1), None);
    }

    fn placement(id: &str) -> Placement {
        Placement {
            id: id.into(),
            pose: mundus_world::Pose {
                translation: [0.; 3],
                rotation: [0., 0., 0., 1.],
            },
            base: "shared-model".into(),
            marker: None,
            origin: None,
        }
    }

    #[test]
    fn terrain_tag_never_aliases_a_placement_row() {
        let objects = [placement("object")];
        assert!(Rows::new(TERRAIN_PICK_TAG - 1, &objects).is_none());
        assert_eq!(
            Rows::new(TERRAIN_PICK_TAG - 2, &objects).unwrap().tag(0),
            Some(TERRAIN_PICK_TAG - 1)
        );
        assert_eq!(
            Rows::new(PREVIEW_TAG - 1, &objects).unwrap().tag(0),
            Some(PREVIEW_TAG)
        );
    }

    #[test]
    fn packed_pick_tags_leave_zero_unassigned_and_reject_overflow() {
        let rows = Rows {
            first: u32::MAX - 1,
            ids: [Box::from("placement")].into(),
            by_id: [0].into(),
        };
        assert_eq!(rows.tag(0), Some(u32::MAX));
        assert_eq!(rows.tag(1), None);
        assert_eq!(rows.id(u32::MAX - 1), Some("placement"));
        assert_eq!(rows.id(u32::MAX), None);
        assert_eq!(rows.id(u32::MAX - 2), None);
        assert_eq!(rows.find("placement"), Some(0));
        assert_eq!(rows.find("another placement"), None);
    }

    #[test]
    fn a_reused_tag_range_is_resolved_by_current_placement_id() {
        let old = Rows::new(4, &[placement("removed"), placement("retained")]).unwrap();
        let new = Rows::new(4, &[placement("replacement"), placement("retained")]).unwrap();
        assert_eq!(old.find("removed").and_then(|row| old.tag(row)), Some(5));
        assert_eq!(new.id(4), Some("replacement"));
        assert_eq!(new.find("removed"), None);
        assert_eq!(new.find("retained").and_then(|row| new.tag(row)), Some(6));
    }
}
