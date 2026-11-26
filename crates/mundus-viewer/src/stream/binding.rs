use super::{
    DrawLodSelection, LodMaterialReadiness, MeshSlotBinding, PlacementDemand, PlacementDraws, Tier,
};
use crate::{geometry::MeshStream, texture::TextureView};
use bevy::prelude::*;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct BindingWakeups {
    slots: HashMap<usize, SlotBinding>,
    changed: HashSet<usize>,
    material_epoch: u64,
    changed_materials: Vec<AssetId<StandardMaterial>>,
    pass: u64,
}

struct SlotBinding {
    visit: u64,
    selected: Option<(Tier, AssetId<Mesh>, DrawLodSelection)>,
    representations: Vec<AssetId<Mesh>>,
}

impl BindingWakeups {
    pub(super) fn collect(
        &mut self,
        demand: &PlacementDemand,
        geometry: &MeshStream,
        materials: LodMaterialReadiness<'_>,
        bindings: &mut HashMap<usize, Option<MeshSlotBinding>>,
    ) {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.geometry.binding_dependencies").entered();
        self.pass += 1;
        self.changed.clear();
        self.changed_materials.clear();
        if demand.binding_views().is_none() {
            self.slots.clear();
            return;
        }
        if self.material_epoch != materials.epoch {
            self.changed_materials.extend(
                materials
                    .revisions
                    .iter()
                    .filter_map(|(&id, &revision)| (revision > self.material_epoch).then_some(id)),
            );
            self.material_epoch = materials.epoch;
        }
        for &slot in demand.meshes.keys() {
            let mut binding = MeshSlotBinding::selected(geometry, slot);
            let selected = binding
                .as_mut()
                .map(|binding| (binding.tier, binding.mesh, *binding.lods(geometry, slot)));
            let previous = self.slots.entry(slot).or_insert_with(|| SlotBinding {
                visit: 0,
                selected: None,
                representations: Vec::new(),
            });
            previous.visit = self.pass;
            let representations_changed = geometry.has_binding_materials(slot)
                && previous.representations.iter().copied().ne(geometry
                    .representation_handles(slot)
                    .map(|(_, mesh)| mesh.id()));
            if representations_changed {
                previous.representations.clear();
                previous.representations.extend(
                    geometry
                        .representation_handles(slot)
                        .map(|(_, mesh)| mesh.id()),
                );
            }
            if representations_changed || previous.selected != selected {
                self.changed.insert(slot);
                previous.selected = selected;
            }
            bindings.insert(slot, binding);
        }
        self.slots.retain(|_, slot| slot.visit == self.pass);
    }

    pub(super) fn changed(&self, draws: &PlacementDraws) -> bool {
        let mesh_changed = if self.changed.len() <= draws.mesh_groups.len() {
            self.changed
                .iter()
                .any(|slot| draws.mesh_groups.contains_key(slot))
        } else {
            draws
                .mesh_groups
                .keys()
                .any(|slot| self.changed.contains(slot))
        };
        mesh_changed
            || self
                .changed_materials
                .iter()
                .any(|id| draws.binding_materials.contains(id))
    }
}

pub(super) struct PageBinding {
    main: TextureView,
    reflected: Option<TextureView>,
    pub radius: (f64, f64),
    source: u64,
    shadows: bool,
    separate_main_color: bool,
}

impl PageBinding {
    pub(super) fn new(
        draws: &PlacementDraws,
        demand: &PlacementDemand,
        shadows: bool,
        separate_main_color: bool,
    ) -> Option<Self> {
        let (main, reflected) = demand.binding_views()?;
        let [min, max] = draws.index.bounds?;
        let radius = if demand.uses_motion_binding() {
            let eye = demand.main_eye_position()?;
            let distance = eye.distance(eye.clamp(min.as_dvec3(), max.as_dvec3()));
            if distance <= 8.0 || !distance.is_finite() || draws.skinned_root.is_some() {
                return None;
            }
            let translation = distance / 48.0;
            let angular = if demand.outside_binding_views([min, max], (translation, 0.13)) {
                0.13
            } else {
                (0.013 + distance * 0.000024).min(0.032)
            };
            (translation, angular)
        } else {
            if !demand.binding_eye_changed()
                || draws.skinned_root.is_some()
                || !demand.outside_binding_views([min, max], (0.0, 0.0))
            {
                return None;
            }
            (0.0, 0.0)
        };
        Some(Self {
            main: main.clone(),
            reflected: reflected.cloned(),
            radius,
            source: draws.projection_revision,
            shadows,
            separate_main_color,
        })
    }

    pub(super) fn contains(
        &self,
        draws: &PlacementDraws,
        demand: &PlacementDemand,
        shadows: bool,
        separate_main_color: bool,
    ) -> bool {
        let Some((main, reflected)) = demand.binding_views() else {
            return false;
        };
        if self.source != draws.projection_revision
            || self.shadows != shadows
            || self.separate_main_color != separate_main_color
        {
            return false;
        }
        let exact = self.radius == (0.0, 0.0);
        if exact == demand.uses_motion_binding() {
            return false;
        }
        let within = |view: &TextureView, anchor: &TextureView| {
            if exact {
                view.same_position_projection(anchor)
            } else {
                view == anchor
                    || view.motion_from(anchor).is_some_and(|(distance, chord)| {
                        distance <= self.radius.0 && chord <= self.radius.1
                    })
            }
        };
        if !within(main, &self.main)
            || !match (reflected, self.reflected.as_ref()) {
                (None, None) => true,
                (Some(view), Some(anchor)) => within(view, anchor),
                _ => false,
            }
        {
            return false;
        }
        // A page outside both old and current color crops still uses the same
        // radial caster floor when the eye rotates in place.
        !exact
            || (main == &self.main && reflected == self.reflected.as_ref())
            || draws
                .index
                .bounds
                .is_some_and(|bounds| demand.outside_binding_views(bounds, self.radius))
    }
}
