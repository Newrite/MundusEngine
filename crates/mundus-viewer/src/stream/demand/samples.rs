use super::{
    DemandView, ForestDemandCut, PlacementDemand, PlacementDraws, SampledDemandChanges, ViewPixels,
};
use crate::stream::{Resident, motion_deadlines::MotionDeadlines};
use crate::texture::{CullingVolume, RadialDemand, TextureRefinementSources, TextureView};
use bevy::prelude::*;
use mundus_world::PlacementPageId;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::Range,
    sync::{Arc, Weak},
};

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Slot {
    Mesh(DemandView, usize),
    Spatial(usize),
    Texture(DemandView, usize),
}

type Contributions = Vec<(Slot, u32)>;

pub(super) struct DemandSamples {
    room: Entity,
    eyes: [Option<EyeSamples>; 2],
    pages: HashMap<(Entity, DemandView), PageSample>,
    refining_pages: HashSet<(Entity, DemandView)>,
    coarse_forest: Contributions,
    maxima: HashMap<Slot, BTreeMap<u32, usize>>,
    changed: HashSet<Slot>,
    published: SampledDemandChanges,
    scratch: HashMap<Slot, u32>,
    staged_slots: Contributions,
    #[cfg(test)]
    pub(super) last_visited: usize,
}

type Page = Option<PlacementPageId>;

struct EyeSamples {
    view: TextureView,
    owner: DemandView,
    deadlines: MotionDeadlines<Page>,
    roots: HashMap<Page, [Option<Entity>; 2]>,
}

impl EyeSamples {
    fn new(projection: Projection<'_>) -> Self {
        Self {
            view: projection.view.clone(),
            owner: projection.owner,
            deadlines: MotionDeadlines::new(4096.0),
            roots: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Projection<'a> {
    pub view: &'a TextureView,
    pub radial: &'a RadialDemand,
    pub forest: Option<&'a ForestDemandCut>,
    pub channel: DemandView,
    pub owner: DemandView,
}

struct PageSample {
    anchor: TextureView,
    translation: f64,
    source: u64,
    residual: Option<Weak<()>>,
    slots: Contributions,
    page: Option<PlacementPageId>,
    refinement_groups: Vec<(usize, Range<usize>)>,
    refinement_slots: Vec<usize>,
}

impl DemandSamples {
    pub(super) fn new(room: Entity) -> Self {
        Self {
            room,
            eyes: [None, None],
            pages: HashMap::new(),
            refining_pages: HashSet::new(),
            coarse_forest: Vec::new(),
            maxima: HashMap::new(),
            changed: HashSet::new(),
            published: SampledDemandChanges::default(),
            scratch: HashMap::new(),
            staged_slots: Vec::new(),
            #[cfg(test)]
            last_visited: 0,
        }
    }

    pub(super) fn room(&self) -> Entity {
        self.room
    }

    pub(super) fn collect(
        &mut self,
        demand: &mut PlacementDemand,
        room: &Resident,
        projections: [Option<Projection<'_>>; 2],
        dirty: Option<&BTreeSet<PlacementPageId>>,
        untracked_change: bool,
        coarse_changed: bool,
    ) -> bool {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.placement_demand.samples").entered();
        let mut work = SampleWork::default();
        let sources = demand.texture_refinement_sources.as_ref();
        {
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.update.placement_demand.sample_pages").entered();
            for (eye, projection) in projections.into_iter().enumerate() {
                let channel = [DemandView::Main, DemandView::Reflected][eye];
                let prior = self.eyes[eye].take().filter(|previous| {
                    if projection.is_some_and(|projection| projection.owner == previous.owner) {
                        return true;
                    }
                    for root in previous.roots.values().flatten().flatten() {
                        self.remove_sample(*root, channel, &mut work);
                    }
                    false
                });
                let Some(projection) = projection else {
                    continue;
                };
                let translation = prior
                    .as_ref()
                    .and_then(|old| projection.view.translation_from(&old.view));
                let mut eye_samples = prior.unwrap_or_else(|| EyeSamples::new(projection));
                let mut pending = BTreeSet::new();
                if let Some(distance) = translation
                    && !untracked_change
                {
                    eye_samples.deadlines.advance(distance, &mut pending);
                    pending.extend(dirty.into_iter().flatten().copied().map(Some));
                    ForestDemandCut::projected_changes(
                        demand.forest[eye].as_ref(),
                        projection.forest,
                        |id| {
                            pending.insert(Some(id));
                        },
                    );
                } else {
                    pending.insert(None);
                    pending.extend(eye_samples.roots.keys().copied());
                    if let Some(pages) = &room.pages {
                        pending.extend(pages.resident.keys().copied().map(Some));
                    }
                }
                eye_samples.view.clone_from(projection.view);
                for page in pending {
                    self.sample_page(room, page, projection, sources, &mut eye_samples, &mut work);
                }
                self.eyes[eye] = Some(eye_samples);
            }
        }
        #[cfg(test)]
        {
            self.last_visited = work.visited;
        }
        if coarse_changed {
            let mut coarse = Vec::new();
            if let Some(forest) = projections[0].and_then(|projection| projection.forest) {
                forest.for_each_coarse_mesh(|slot| {
                    coarse.push((Slot::Mesh(DemandView::Main, slot), 0))
                });
            }
            coarse.sort_unstable();
            coarse.dedup();
            replace(
                &mut self.maxima,
                &mut self.changed,
                &self.coarse_forest,
                &coarse,
            );
            self.coarse_forest = coarse;
        }
        let mut changed = 0;
        self.published.meshes.clear();
        self.published.textures.clear();
        for slot in self.changed.drain() {
            let pixels = self
                .maxima
                .get(&slot)
                .and_then(|values| values.last_key_value())
                .map(|(&pixels, _)| pixels);
            let old = match slot {
                Slot::Mesh(owner, id) => publish(&mut demand.meshes, owner, id, pixels),
                Slot::Texture(owner, id) => publish(&mut demand.textures, owner, id, pixels),
                Slot::Spatial(id) => {
                    let present = if pixels.is_some() {
                        !demand.spatial_meshes.insert(id)
                    } else {
                        demand.spatial_meshes.remove(&id)
                    };
                    present.then_some(0)
                }
            };
            if old != pixels {
                changed += 1;
                match slot {
                    Slot::Mesh(_, id) | Slot::Spatial(id) => self.published.meshes.push(id),
                    Slot::Texture(_, id) => self.published.textures.push(id),
                }
            }
        }
        if changed != 0 {
            self.published.meshes.sort_unstable();
            self.published.meshes.dedup();
            self.published.textures.sort_unstable();
            self.published.textures.dedup();
            self.published = demand
                .sampled_changes
                .replace(std::mem::take(&mut self.published))
                .unwrap_or_default();
        }
        debug!(target: "mundus_viewer::stream::demand_work", frame = demand.application_frame,
            draw_sets = work.visited, projected_draw_sets = work.projected, removed_draw_sets = work.removed,
            groups = work.groups, exact_subjects = 0, changed_slots = changed,
            meshes = demand.meshes.len(), textures = demand.textures.len(), "placement demand updated");
        changed != 0
    }

    fn sample_page(
        &mut self,
        room: &Resident,
        page: Page,
        projection: Projection<'_>,
        sources: Option<&TextureRefinementSources>,
        eye: &mut EyeSamples,
        work: &mut SampleWork,
    ) {
        let mut roots = [None; 2];
        let mut remaining = None::<f64>;
        let mut sample_section = |section: usize, draws: &PlacementDraws, use_cut| {
            roots[section] = Some(draws.root);
            let margin = self.sample(
                draws,
                page,
                Projection {
                    forest: projection.forest.filter(|_| use_cut),
                    ..projection
                },
                sources,
                work,
            );
            remaining = Some(remaining.map_or(margin, |prior| prior.min(margin)));
        };
        if let Some(id) = page {
            if let Some(page) = room
                .pages
                .as_ref()
                .and_then(|pages| pages.resident.get(&id))
            {
                for (section, (draws, preparation)) in page.sections().enumerate() {
                    sample_section(section, draws, section == 0 || preparation.ready());
                }
            }
        } else {
            sample_section(0, &room.placements, false);
        }
        let previous = if let Some(remaining) = remaining {
            eye.deadlines.schedule(page, remaining);
            eye.roots.insert(page, roots)
        } else {
            eye.deadlines.remove(page);
            eye.roots.remove(&page)
        };
        for root in previous.into_iter().flatten().flatten() {
            if !roots.contains(&Some(root)) {
                self.remove_sample(root, projection.channel, work);
            }
        }
    }

    fn remove_sample(&mut self, root: Entity, channel: DemandView, work: &mut SampleWork) {
        let key = (root, channel);
        if let Some(sample) = self.pages.remove(&key) {
            replace(&mut self.maxima, &mut self.changed, &sample.slots, &[]);
            self.refining_pages.remove(&key);
            work.removed += 1;
        }
    }

    /// Only the page groups whose finer tail needs additional I/O participate
    /// in the live-view projection. The original index owns their bounds.
    pub(super) fn refine_textures(
        &self,
        room: &Resident,
        projections: [Option<Projection<'_>>; 2],
        volumes: [Option<&CullingVolume>; 2],
        pixels: &mut BTreeMap<usize, u32>,
    ) {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.placement_demand.texture_refinement").entered();
        let mut groups = 0;
        for &(root, channel) in &self.refining_pages {
            let sample = &self.pages[&(root, channel)];
            let eye = usize::from(channel == DemandView::Reflected);
            let (Some(projection), Some(volume)) = (projections[eye], volumes[eye]) else {
                continue;
            };
            let draws = match sample.page {
                None => Some(&room.placements),
                Some(page) => room
                    .pages
                    .as_ref()
                    .and_then(|pages| pages.resident.get(&page))
                    .and_then(|page| page.sections().find(|(draws, _)| draws.root == root))
                    .map(|(draws, _)| draws),
            };
            let Some(draws) = draws.filter(|draws| draws.root == root) else {
                continue;
            };
            let index = if let Some(expected) = &sample.residual {
                let binding = sample
                    .page
                    .and_then(|id| projection.forest?.page_binding(id, root));
                let Some((residual, _)) =
                    binding.filter(|(_, generation)| expected.as_ptr() == Arc::as_ptr(generation))
                else {
                    continue;
                };
                &residual.index
            } else {
                &draws.index
            };
            for (group, slots) in &sample.refinement_groups {
                groups += 1;
                let slots = &sample.refinement_slots[slots.clone()];
                let floor = slots
                    .iter()
                    .map(|slot| pixels.get(slot).copied().unwrap_or(0))
                    .min()
                    .unwrap_or_default();
                let projected =
                    index.maximum(&index.groups[*group], Some(volume), floor, |bounds| {
                        projection.view.pixels(bounds)
                    });
                if projected > floor {
                    for &slot in slots {
                        let prior = pixels.entry(slot).or_default();
                        *prior = (*prior).max(projected);
                    }
                }
            }
        }
        debug!(target: "mundus_viewer::stream::demand_work", groups, texture_slots = pixels.len(),
            "projected expensive texture refinements");
    }

    fn sample(
        &mut self,
        draws: &PlacementDraws,
        page: Option<PlacementPageId>,
        projection: Projection<'_>,
        sources: Option<&TextureRefinementSources>,
        work: &mut SampleWork,
    ) -> f64 {
        work.visited += 1;
        let Projection {
            view,
            radial,
            forest,
            channel,
            owner,
            ..
        } = projection;
        let key = (draws.root, channel);
        let residual = page.and_then(|id| forest?.page_binding(id, draws.root));
        let generation = residual.map(|(_, generation)| Arc::as_ptr(generation));
        if let Some(sample) = self.pages.get(&key)
            && sample.source == draws.projection_revision
            && sample.residual.as_ref().map(Weak::as_ptr) == generation
            && let Some(distance) = view.translation_from(&sample.anchor)
            && distance <= sample.translation
        {
            return sample.translation - distance;
        }
        work.projected += 1;
        let index = residual.map_or(&draws.index, |(page, _)| &page.index);
        let translation = index.bounds.map_or(f64::INFINITY, |bounds| {
            // Reuse the estimate while the closest possible depth can change
            // by only a small fraction. At the page itself, follow the eye.
            radial.distance(bounds) / 28.0
        });
        if channel == DemandView::Main {
            for (&slot, group) in &draws.mesh_groups {
                self.scratch.insert(Slot::Mesh(owner, slot), 0);
                if group.spatial_count > 0 {
                    self.scratch.insert(Slot::Spatial(slot), 0);
                }
            }
        }
        let mut refinement_groups = Vec::new();
        let mut refinement_slots = Vec::new();
        for (group_index, group) in index.groups.iter().enumerate() {
            work.groups += 1;
            let (bounds, diameter) = index.group_extent(group);
            let pixels = radial.pixels(bounds, diameter, translation);
            if pixels == 0 {
                continue;
            }
            let slots = group
                .mesh
                .map(|slot| Slot::Mesh(owner, slot))
                .into_iter()
                .chain(
                    group
                        .textures
                        .iter()
                        .map(|(_, slot)| Slot::Texture(owner, slot)),
                );
            let start = refinement_slots.len();
            for slot in slots {
                let current = self.scratch.entry(slot).or_default();
                *current = (*current).max(pixels);
                let Some(sources) = sources else { continue };
                match slot {
                    Slot::Mesh(_, id) => refinement_slots.extend(sources.mesh_textures(id, pixels)),
                    Slot::Texture(_, id) => {
                        if sources.texture(id, pixels) && !refinement_slots[start..].contains(&id) {
                            refinement_slots.push(id);
                        }
                    }
                    Slot::Spatial(_) => {}
                }
            }
            if start != refinement_slots.len() {
                refinement_groups.push((group_index, start..refinement_slots.len()));
            }
        }
        let mut slots = std::mem::take(&mut self.staged_slots);
        slots.extend(self.scratch.drain());
        slots.sort_unstable_by_key(|&(slot, _)| slot);
        let sample = PageSample {
            anchor: view.clone(),
            translation,
            source: draws.projection_revision,
            residual: residual.map(|(_, generation)| Arc::downgrade(generation)),
            slots,
            page,
            refinement_groups,
            refinement_slots,
        };
        if sample.refinement_groups.is_empty() {
            self.refining_pages.remove(&key);
        } else {
            self.refining_pages.insert(key);
        }
        let old = self.pages.insert(key, sample);
        replace(
            &mut self.maxima,
            &mut self.changed,
            old.as_ref().map_or(&[], |old| old.slots.as_slice()),
            &self.pages[&key].slots,
        );
        if let Some(mut old) = old {
            old.slots.clear();
            self.staged_slots = old.slots;
        }
        translation
    }
}

#[derive(Default)]
struct SampleWork {
    visited: usize,
    projected: usize,
    removed: usize,
    groups: usize,
}

fn replace(
    maxima: &mut HashMap<Slot, BTreeMap<u32, usize>>,
    changed: &mut HashSet<Slot>,
    mut old: &[(Slot, u32)],
    mut new: &[(Slot, u32)],
) {
    while let Some(&(slot, pixels)) = old.first() {
        if new.first().is_some_and(|&(next, _)| next < slot) {
            add(maxima, changed, new[0]);
            new = &new[1..];
            continue;
        }
        old = &old[1..];
        if new.first() == Some(&(slot, pixels)) {
            new = &new[1..];
            continue;
        }
        let values = maxima.get_mut(&slot).expect("previous demand contribution");
        let count = values.get_mut(&pixels).expect("previous pixel estimate");
        *count -= 1;
        if *count == 0 {
            values.remove(&pixels);
            if values.is_empty() {
                maxima.remove(&slot);
            }
        }
        changed.insert(slot);
    }
    for &entry in new {
        add(maxima, changed, entry);
    }
}

fn add(
    maxima: &mut HashMap<Slot, BTreeMap<u32, usize>>,
    changed: &mut HashSet<Slot>,
    (slot, pixels): (Slot, u32),
) {
    *maxima.entry(slot).or_default().entry(pixels).or_default() += 1;
    changed.insert(slot);
}

fn publish(
    map: &mut HashMap<usize, ViewPixels>,
    owner: DemandView,
    slot: usize,
    pixels: Option<u32>,
) -> Option<u32> {
    let values = map.entry(slot).or_default();
    let field = match owner {
        DemandView::Main => &mut values.main,
        DemandView::Portal => &mut values.portal,
        DemandView::Reflected => &mut values.reflected,
    };
    let old = std::mem::replace(field, pixels);
    if *values == ViewPixels::default() {
        map.remove(&slot);
    }
    old
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_expansion_and_removal_only_change_affected_resource_maxima() {
        let first = Slot::Mesh(DemandView::Main, 3);
        let second = Slot::Mesh(DemandView::Main, 5);
        let mut maxima = HashMap::new();
        let mut changed = HashSet::new();
        let large = [(first, 30), (second, 0)];
        let small = [(first, 10)];
        let equal = [(first, 30)];
        replace(&mut maxima, &mut changed, &[], &large);
        replace(&mut maxima, &mut changed, &[], &small);
        replace(&mut maxima, &mut changed, &[], &equal);
        changed.clear();
        replace(
            &mut maxima,
            &mut changed,
            &large,
            &[(first, 20), (second, 0)],
        );
        assert!(changed == HashSet::from([first]));
        assert_eq!(maxima[&first].last_key_value(), Some((&30, &1)));
        replace(&mut maxima, &mut changed, &equal, &[]);
        assert_eq!(maxima[&first].last_key_value(), Some((&20, &1)));
        replace(&mut maxima, &mut changed, &[(first, 20), (second, 0)], &[]);
        assert_eq!(maxima[&first].last_key_value(), Some((&10, &1)));
        assert!(!maxima.contains_key(&second));
    }
}
