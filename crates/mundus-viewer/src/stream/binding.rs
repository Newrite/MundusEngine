use super::{
    DrawLodSelection, LodMaterialReadiness, MeshSlotBinding, PlacementDemand, PlacementDraws,
    SpatialDraw, Tier,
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
    selected: Option<(Tier, AssetId<Mesh>, Option<DrawLodSelection>)>,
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
            let has_material_lods = geometry.has_binding_materials(slot);
            let selected = binding.as_mut().map(|binding| {
                let has_draw_lods = demand.spatial_meshes.contains(&slot)
                    || has_material_lods
                    || binding.forest.is_some();
                let lods = has_draw_lods.then(|| *binding.lods(geometry, slot));
                (binding.tier, binding.mesh, lods)
            });
            let previous = self.slots.entry(slot).or_insert_with(|| SlotBinding {
                visit: 0,
                selected: None,
                representations: Vec::new(),
            });
            previous.visit = self.pass;
            let representations_changed = has_material_lods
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
    outside: bool,
    retained_hidden_color: bool,
    color_bounds: Option<[Vec3; 2]>,
    // Sorted mesh slots whose current selection uses a view footprint.
    pub heading_groups: Vec<HeadingGroup>,
}

pub(super) struct HeadingGroup {
    pub slot: usize,
    pub color_only: bool,
}

pub(super) enum PageBindingReuse {
    Current,
    Heading {
        outside: bool,
        retain_hidden_color: bool,
    },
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
            if draws.skinned_root.is_some() {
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
            outside: false,
            retained_hidden_color: false,
            color_bounds: None,
            heading_groups: Vec::new(),
        })
    }

    pub(super) fn reuse(
        &self,
        draws: &PlacementDraws,
        demand: &PlacementDemand,
        shadows: bool,
        separate_main_color: bool,
    ) -> Option<PageBindingReuse> {
        let (main, reflected) = demand.binding_views()?;
        if self.source != draws.projection_revision
            || self.shadows != shadows
            || self.separate_main_color != separate_main_color
        {
            return None;
        }
        let exact = self.radius == (0.0, 0.0);
        if exact == demand.uses_motion_binding() {
            return None;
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
            return None;
        }
        if !exact
            || (main == &self.main && reflected == self.reflected.as_ref())
            || self.heading_groups.is_empty()
        {
            return Some(PageBindingReuse::Current);
        }
        let outside = self.outside_views(draws, demand);
        // Projected choices also stay valid when both headings exclude the page.
        if self.outside && outside {
            return Some(PageBindingReuse::Current);
        }
        Some(PageBindingReuse::Heading {
            outside,
            retain_hidden_color: outside && reflected.is_none() && self.color_bounds.is_some(),
        })
    }

    fn outside_views(&self, draws: &PlacementDraws, demand: &PlacementDemand) -> bool {
        draws
            .index
            .bounds
            .is_some_and(|bounds| demand.outside_binding_views(bounds, self.radius))
            && self
                .color_bounds
                .is_none_or(|bounds| demand.outside_binding_views(bounds, self.radius))
    }

    pub(super) fn set_color_bounds(
        &mut self,
        bounds: Option<[Vec3; 2]>,
        draws: &PlacementDraws,
        demand: &PlacementDemand,
    ) {
        self.color_bounds = bounds;
        self.outside = self.radius == (0.0, 0.0) && self.outside_views(draws, demand);
    }

    pub(super) fn update_heading(
        &mut self,
        demand: &PlacementDemand,
        outside: bool,
        retain_hidden_color: bool,
    ) {
        let (main, reflected) = demand.binding_views().expect("fixed-position view");
        self.main = main.clone();
        self.reflected = reflected.cloned();
        self.outside = outside;
        self.retained_hidden_color = retain_hidden_color;
    }

    pub(super) fn retained_footprint(&self, slot: usize, lod: &SpatialDraw) -> Option<u32> {
        if !self.retained_hidden_color {
            return None;
        }
        let group = self
            .heading_groups
            .binary_search_by_key(&slot, |group| group.slot)
            .ok()?;
        self.heading_groups[group].color_only.then(|| {
            self.main
                .culling_volume()
                .filter(|_| self.shadows)
                .map_or(0, |volume| {
                    volume.with_shadow_draw_floor(lod.bounds, lod.diameter, 0)
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_vfs::Vfs;
    use std::{sync::Arc, time::Duration};

    #[test]
    fn exact_page_replays_only_projected_groups_after_a_turn() {
        let mut stream = super::super::Stream::new(Arc::new(Vfs::new(Vec::new())), Duration::ZERO);
        stream.static_mesh_batch_spatial_lod = true;
        let mut draws = PlacementDraws::empty(Entity::PLACEHOLDER);
        draws.index.bounds = Some([Vec3::new(-1.0, -1.0, -100.0), Vec3::new(1.0, 1.0, -98.0)]);
        let size = UVec2::new(900, 600);
        let view = TextureView::main(Transform::IDENTITY, size);
        let turned = TextureView::main(Transform::from_rotation(Quat::from_rotation_y(3.0)), size);
        let moved = TextureView::main(Transform::from_xyz(1.0, 0.0, 0.0), size);
        let mut demand = PlacementDemand::default();
        demand.collect(&stream, "room", &view, None, false, None);
        let mut binding = PageBinding::new(&draws, &demand, true, true).unwrap();
        binding.set_color_bounds(draws.index.bounds, &draws, &demand);
        demand.collect(&stream, "room", &turned, None, false, None);
        assert!(matches!(
            binding.reuse(&draws, &demand, true, true),
            Some(PageBindingReuse::Current)
        ));
        binding.heading_groups.push(HeadingGroup {
            slot: 5,
            color_only: true,
        });
        let Some(PageBindingReuse::Heading {
            outside,
            retain_hidden_color,
        }) = binding.reuse(&draws, &demand, true, true)
        else {
            panic!("projected choices need the new heading");
        };
        assert!(outside);
        assert!(retain_hidden_color);
        binding.update_heading(&demand, outside, retain_hidden_color);
        assert!(matches!(
            binding.reuse(&draws, &demand, true, true),
            Some(PageBindingReuse::Current)
        ));
        assert!(binding.reuse(&draws, &demand, false, true).is_none());
        assert!(binding.reuse(&draws, &demand, true, false).is_none());
        demand.collect(&stream, "room", &moved, None, false, None);
        assert!(binding.reuse(&draws, &demand, true, true).is_none());
    }
}
