use super::{BindingWakeups, PlacementDemand, PlacementDraws, TextureView};
use crate::stream::{
    demand::ForestDemandCut,
    placement_pages::{PageDraws, PageRoom},
};
use bevy::prelude::*;
use mundus_world::PlacementPageId;
use std::collections::{BTreeSet, HashMap, HashSet};

// Each axis is a cumulative upper bound on motion from a sample. Upward
// rounding of travel and downward rounding of remaining margin can wake a
// page early. The page still checks the original, two-eye sample before binding.
const TRANSLATION_UNITS: f64 = 4096.0;
const ROTATION_UNITS: f64 = 1_000_000.0;

#[derive(Default)]
struct MotionDeadlines {
    travelled: u64,
    due: BTreeSet<(u64, PlacementPageId)>,
}

#[derive(Default)]
pub(super) struct BindingDeadlines {
    translation: MotionDeadlines,
    rotation: MotionDeadlines,
    pages: HashMap<PlacementPageId, (u64, u64)>,
}

impl BindingDeadlines {
    pub(super) fn advance(
        &mut self,
        distance: f64,
        chord: f64,
        work: &mut BTreeSet<PlacementPageId>,
    ) {
        self.translation.travelled = self
            .translation
            .travelled
            .saturating_add((distance * TRANSLATION_UNITS).ceil() as u64);
        self.rotation.travelled = self
            .rotation
            .travelled
            .saturating_add((chord * ROTATION_UNITS).ceil() as u64);
        for axis in [&mut self.translation, &mut self.rotation] {
            while let Some(&(deadline, id)) = axis.due.first() {
                if deadline > axis.travelled {
                    break;
                }
                axis.due.pop_first();
                work.insert(id);
            }
        }
        if self.translation.travelled == u64::MAX || self.rotation.travelled == u64::MAX {
            work.extend(self.pages.keys().copied());
            *self = Self::default();
        }
    }

    pub(super) fn schedule(&mut self, id: PlacementPageId, remaining: Option<(f64, f64)>) {
        self.remove(id);
        if let Some((distance, angle)) = remaining {
            // A zero margin is safe until the next nonzero movement.
            let until = |axis: &MotionDeadlines, remaining: f64, units: f64| {
                axis.travelled
                    .saturating_add(((remaining * units).floor() as u64).max(1))
            };
            let translation = until(&self.translation, distance, TRANSLATION_UNITS);
            let rotation = until(&self.rotation, angle, ROTATION_UNITS);
            self.translation.due.insert((translation, id));
            self.rotation.due.insert((rotation, id));
            self.pages.insert(id, (translation, rotation));
        }
    }

    pub(super) fn remove(&mut self, id: PlacementPageId) {
        if let Some((translation, rotation)) = self.pages.remove(&id) {
            self.translation.due.remove(&(translation, id));
            self.rotation.due.remove(&(rotation, id));
        }
    }
}

#[derive(Default)]
pub(in crate::stream) struct BindingPages {
    room: Option<Entity>,
    view: Option<View>,
    forest: Option<ForestDemandCut>,
    roots: HashMap<Entity, PlacementPageId>,
    mesh_pages: HashMap<usize, HashSet<Entity>>,
    material_pages: HashMap<AssetId<StandardMaterial>, HashSet<Entity>>,
    changed: BTreeSet<PlacementPageId>,
    deadlines: BindingDeadlines,
    unsampled: HashSet<PlacementPageId>,
    projected_heading: HashSet<PlacementPageId>,
}

#[derive(PartialEq)]
struct View {
    main: TextureView,
    reflected: Option<TextureView>,
    motion: bool,
    separate_main_color: bool,
}

impl View {
    fn change_from(&self, prior: &Self) -> Option<(f64, f64)> {
        if self.motion != prior.motion || self.separate_main_color != prior.separate_main_color {
            return None;
        }
        let step = |next: &TextureView, old: &TextureView| {
            if next == old {
                Some((0.0, 0.0))
            } else {
                next.motion_from(old)
            }
        };
        let (distance, chord) = step(&self.main, &prior.main)?;
        match (&self.reflected, &prior.reflected) {
            (None, None) => Some((distance, chord)),
            (Some(next), Some(old)) => {
                let (other_distance, other_chord) = step(next, old)?;
                Some((distance.max(other_distance), chord.max(other_chord)))
            }
            _ => None,
        }
    }
}

impl BindingPages {
    pub(in crate::stream) fn clear(&mut self) {
        if self.room.is_some() {
            *self = Self::default();
        }
    }

    pub(in crate::stream) fn suspend(&mut self) {
        if self.view.take().is_some() {
            self.forest = None;
            self.deadlines = BindingDeadlines::default();
            self.unsampled.clear();
            self.projected_heading.clear();
        }
    }

    pub(in crate::stream) fn section_changed(&mut self, room: Entity, id: PlacementPageId) {
        if self.room == Some(room) {
            self.changed.insert(id);
        }
    }

    pub(in crate::stream) fn release(&mut self, draws: &PlacementDraws) {
        let Some(id) = self.roots.remove(&draws.root) else {
            return;
        };
        remove_root(&mut self.mesh_pages, draws.mesh_groups.keys(), draws.root);
        remove_root(
            &mut self.material_pages,
            &draws.binding_materials,
            draws.root,
        );
        self.changed.insert(id);
        self.deadlines.remove(id);
        self.unsampled.remove(&id);
        self.projected_heading.remove(&id);
    }

    pub(in crate::stream) fn register_pending(
        &mut self,
        owner: Entity,
        room: &PageRoom,
        mut work: Option<&mut BTreeSet<PlacementPageId>>,
    ) {
        if self.room != Some(owner) {
            self.clear();
            self.room = Some(owner);
            self.changed.extend(room.resident.keys().copied());
        }
        while let Some(id) = self.changed.pop_first() {
            let Some(page) = room.resident.get(&id) else {
                continue;
            };
            if let Some(work) = &mut work {
                work.insert(id);
            }
            for (draws, _) in page.sections() {
                if self.roots.insert(draws.root, id).is_none() {
                    for &slot in draws.mesh_groups.keys() {
                        self.mesh_pages.entry(slot).or_default().insert(draws.root);
                    }
                    for &material in &draws.binding_materials {
                        self.material_pages
                            .entry(material)
                            .or_default()
                            .insert(draws.root);
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one page scope and its binding inputs"
    )]
    pub(in crate::stream) fn collect(
        &mut self,
        owner: Entity,
        room: &PageRoom,
        demand: &PlacementDemand,
        forest: Option<&ForestDemandCut>,
        wakeups: &BindingWakeups,
        separate_main_color: bool,
        work: &mut BTreeSet<PlacementPageId>,
    ) -> bool {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.geometry.binding_page_queue").entered();
        let Some((main, reflected)) = demand.binding_views() else {
            self.clear();
            return false;
        };
        let view = View {
            main: main.clone(),
            reflected: reflected.cloned(),
            motion: demand.uses_motion_binding(),
            separate_main_color,
        };
        self.register_pending(owner, room, Some(&mut *work));
        let mut resample_all = false;
        if self.view.as_ref() != Some(&view) {
            let movement = self.view.as_ref().and_then(|prior| view.change_from(prior));
            match movement {
                Some((distance, chord)) if view.motion => {
                    self.deadlines.advance(distance, chord, work);
                    work.extend(&self.unsampled);
                }
                Some((0.0, _)) => {
                    work.extend(&self.projected_heading);
                    work.extend(&self.unsampled);
                }
                _ => {
                    resample_all = true;
                    self.deadlines = BindingDeadlines::default();
                    work.extend(room.resident.keys().copied());
                }
            }
            self.view = Some(view);
        }
        if !resample_all {
            let mesh_pages = wakeups
                .changed
                .iter()
                .filter_map(|slot| self.mesh_pages.get(slot));
            let material_pages = wakeups
                .changed_materials
                .iter()
                .filter_map(|id| self.material_pages.get(id));
            for roots in mesh_pages.chain(material_pages) {
                if work.len() == room.resident.len() {
                    break;
                }
                work.extend(roots.iter().map(|root| self.roots[root]));
            }
            if work.len() < room.resident.len() {
                ForestDemandCut::projected_changes(self.forest.as_ref(), forest, |id| {
                    if room.resident.contains_key(&id) {
                        work.insert(id);
                    }
                });
            }
        }
        self.forest = forest.cloned();
        true
    }

    pub(in crate::stream) fn observe(&mut self, id: PlacementPageId, page: &PageDraws) {
        let Some(view) = &self.view else {
            return;
        };
        let mut remaining = None::<(f64, f64)>;
        let mut unsampled = false;
        let mut heading = false;
        for (draws, _) in page
            .sections()
            .filter(|(draws, _)| !draws.mesh_groups.is_empty())
        {
            if let Some(sample) = &draws.motion_binding {
                heading |= !sample.heading_groups.is_empty();
                if view.motion {
                    let (distance, angle) =
                        sample.motion_remaining(&view.main, view.reflected.as_ref());
                    remaining = Some(
                        remaining
                            .map_or((distance, angle), |(d, a)| (d.min(distance), a.min(angle))),
                    );
                }
            } else {
                unsampled = true;
            }
        }
        self.deadlines.schedule(id, remaining);
        set_membership(&mut self.unsampled, id, unsampled);
        set_membership(&mut self.projected_heading, id, heading);
    }
}

fn remove_root<'a, K: Copy + Eq + std::hash::Hash + 'a>(
    pages: &mut HashMap<K, HashSet<Entity>>,
    keys: impl IntoIterator<Item = &'a K>,
    root: Entity,
) {
    for key in keys {
        if let std::collections::hash_map::Entry::Occupied(mut entry) = pages.entry(*key) {
            entry.get_mut().remove(&root);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }
}

fn set_membership(set: &mut HashSet<PlacementPageId>, id: PlacementPageId, present: bool) {
    if present {
        set.insert(id);
    } else {
        set.remove(&id);
    }
}
