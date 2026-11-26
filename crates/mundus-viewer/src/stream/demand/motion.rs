use super::{DemandView, ForestDemandCut, PlacementDemand, PlacementDraws, ViewPixels};
use crate::stream::Resident;
use crate::texture::{CullingVolume, TextureView};
use bevy::prelude::*;
use mundus_world::PlacementPageId;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Weak},
};

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Slot {
    Mesh(DemandView, usize),
    Spatial(usize),
    Texture(DemandView, usize),
}

type Contributions = Vec<(Slot, u32)>;

#[derive(Default)]
pub(super) struct MotionDemand {
    pages: HashMap<(Entity, DemandView), PageSample>,
    coarse_forest: Contributions,
    maxima: HashMap<Slot, BTreeMap<u32, usize>>,
    changed: HashSet<Slot>,
    scratch: HashMap<Slot, u32>,
    staged_slots: Contributions,
    visit: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Projection<'a> {
    pub view: &'a TextureView,
    pub volume: &'a CullingVolume,
    pub forest: Option<&'a ForestDemandCut>,
    pub channel: DemandView,
    pub owner: DemandView,
}

struct PageSample {
    anchor: TextureView,
    motion: (f64, f64),
    source: u64,
    residual: Option<Weak<()>>,
    slots: Contributions,
    visit: u64,
}

impl MotionDemand {
    pub(super) fn collect(
        &mut self,
        demand: &mut PlacementDemand,
        room: &Resident,
        projections: [Option<Projection<'_>>; 2],
        coarse_changed: bool,
    ) -> bool {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.placement_demand.motion").entered();
        self.visit += 1;
        let mut work = MotionWork::default();
        {
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.update.placement_demand.motion.samples").entered();
            for projection in projections.into_iter().flatten() {
                self.sample(&room.placements, None, projection, &mut work);
                if let Some(pages) = &room.pages {
                    for (&id, page) in &pages.resident {
                        self.sample(&page.draws, Some(id), projection, &mut work);
                    }
                }
            }
        }
        self.pages.retain(|_, sample| {
            if sample.visit == self.visit {
                return true;
            }
            replace(&mut self.maxima, &mut self.changed, &sample.slots, &[]);
            work.removed += 1;
            false
        });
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
            changed += usize::from(old != pixels);
        }
        debug!(target: "mundus_viewer::stream::demand_work", frame = demand.application_frame,
            draw_sets = work.visited, projected_draw_sets = work.projected, removed_draw_sets = work.removed,
            groups = work.groups, exact_subjects = work.subjects, changed_slots = changed,
            meshes = demand.meshes.len(), textures = demand.textures.len(), "placement demand updated");
        changed != 0
    }

    fn sample(
        &mut self,
        draws: &PlacementDraws,
        page: Option<PlacementPageId>,
        projection: Projection<'_>,
        work: &mut MotionWork,
    ) {
        work.visited += 1;
        let Projection {
            view,
            volume,
            forest,
            channel,
            owner,
        } = projection;
        let key = (draws.root, channel);
        let residual = page.and_then(|id| forest?.page_binding(id, draws.root));
        let generation = residual.map(|(_, generation)| Arc::as_ptr(generation));
        if let Some(sample) = self.pages.get_mut(&key) {
            sample.visit = self.visit;
            if sample.source == draws.projection_revision
                && sample.residual.as_ref().map(Weak::as_ptr) == generation
                && (sample.anchor == *view
                    || view
                        .motion_from(&sample.anchor)
                        .is_some_and(|(distance, chord)| {
                            distance <= sample.motion.0 && chord <= sample.motion.1
                        }))
            {
                return;
            }
        }
        work.projected += 1;
        let index = residual.map_or(&draws.index, |(page, _)| &page.index);
        let mut motion = index.bounds.map_or((0.0, 0.0), |[min, max]| {
            let eye = volume.eye_position();
            let distance = eye.distance(eye.clamp(min.as_dvec3(), max.as_dvec3()));
            // Perspective changes more quickly near the eye. Let close pages
            // use exact projection and use a proportional radius farther away.
            if distance <= 8.0 || !distance.is_finite() || page.is_none() {
                (0.0, 0.0)
            } else {
                // Farther pages cross less screen space as the viewer moves.
                (distance / 28.0, (0.020 + distance * 0.000035).min(0.045))
            }
        });
        let estimate = (motion.0 > 0.0).then(|| view.with_crop_margin((0.043 + motion.1) as f32));
        let estimate_volume = estimate.as_ref().and_then(TextureView::culling_volume);
        let projection = estimate.as_ref().unwrap_or(view);
        let projection_volume = estimate_volume.as_ref().unwrap_or(volume);
        let visible = index
            .bounds
            .is_some_and(|bounds| projection_volume.pixel_bound(bounds, 1.0, Vec3::ONE).1 > 0);
        if !visible
            && motion.0 > 0.0
            && let Some(bounds) = index.bounds
        {
            let hidden_motion = (motion.0 * 2.0, 0.13);
            if volume
                .swept_footprint(bounds, 1.0, Vec3::ONE, hidden_motion.0, hidden_motion.1)
                .1
                == 0
            {
                // A page safely outside the crop has only coarse residency
                // demand over a wider range of positions and directions.
                motion = hidden_motion;
            }
        }
        if channel == DemandView::Main {
            for (&slot, group) in &draws.mesh_groups {
                self.scratch.insert(Slot::Mesh(owner, slot), 0);
                if group.spatial_count > 0 {
                    self.scratch.insert(Slot::Spatial(slot), 0);
                }
            }
        }
        if visible {
            for group in &index.groups {
                work.groups += 1;
                let slots = || {
                    group
                        .mesh
                        .map(|slot| Slot::Mesh(owner, slot))
                        .into_iter()
                        .chain(
                            group
                                .textures
                                .iter()
                                .map(|(_, slot)| Slot::Texture(owner, slot)),
                        )
                };
                let Some(floor) = slots()
                    .map(|slot| self.scratch.get(&slot).copied().unwrap_or(0))
                    .min()
                else {
                    continue;
                };
                let pixels = index.maximum(group, Some(projection_volume), floor, |bounds| {
                    work.subjects += 1;
                    projection.pixels(bounds)
                });
                if pixels > floor {
                    for slot in slots() {
                        let current = self.scratch.entry(slot).or_default();
                        *current = (*current).max(pixels);
                    }
                }
            }
        }
        // Allow for the small change in projected size before the page wakes.
        // Keep the coverage margin separate so it does not inflate every
        // footprint to the size of its swept group bounds.
        if estimate.is_some() {
            for pixels in self.scratch.values_mut() {
                *pixels = pixels.saturating_add(*pixels / 16);
            }
        }
        let mut slots = std::mem::take(&mut self.staged_slots);
        slots.extend(self.scratch.drain());
        slots.sort_unstable_by_key(|&(slot, _)| slot);
        let sample = PageSample {
            anchor: view.clone(),
            motion,
            source: draws.projection_revision,
            residual: residual.map(|(_, generation)| Arc::downgrade(generation)),
            slots,
            visit: self.visit,
        };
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
    }
}

#[derive(Default)]
struct MotionWork {
    visited: usize,
    projected: usize,
    removed: usize,
    groups: usize,
    subjects: usize,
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
