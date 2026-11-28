use super::{
    DrawLodSelection, LodMaterialReadiness, MeshSlotBinding, PlacementDemand, PlacementDraws,
    SpatialDraw, Tier,
};
use crate::{
    geometry::MeshStream,
    texture::{RadialDemand, TextureView},
};
use bevy::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU64,
};

mod pages;
#[cfg(test)]
use pages::BindingDeadlines;
pub(super) use pages::BindingPages;

pub(super) fn radial_thresholds_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MUNDUS_BINDING_THRESHOLDS").as_deref() != Ok("0"))
}

pub(super) struct RadialBinding {
    anchor: RadialDemand,
    translation: f64,
    source: u64,
    shadows: bool,
    margin: f64,
    slot_revision: Option<NonZeroU64>,
    pub(super) forest: bool,
}

impl RadialBinding {
    pub(super) fn new(anchor: RadialDemand, translation: f64, source: u64, shadows: bool) -> Self {
        Self {
            anchor,
            translation,
            source,
            shadows,
            margin: f64::INFINITY,
            slot_revision: None,
            forest: false,
        }
    }

    pub(super) fn set_slot_revision(&mut self, revision: Option<NonZeroU64>, forest: bool) {
        self.slot_revision = revision;
        self.forest = forest;
    }

    pub(super) fn slot_is_current(&self, wakeups: &BindingWakeups, slot: usize) -> bool {
        self.slot_revision.is_some()
            && self.slot_revision == wakeups.slots.get(&slot).and_then(|slot| slot.revision)
    }

    pub(super) fn slot_revision_changed(
        &self,
        wakeups: Option<&BindingWakeups>,
        slot: usize,
    ) -> bool {
        self.slot_revision.is_some()
            && !wakeups.is_some_and(|wakeups| self.slot_is_current(wakeups, slot))
    }

    pub(super) fn reusable(
        &self,
        radial: &RadialDemand,
        translation: f64,
        source: u64,
        shadows: bool,
    ) -> bool {
        self.source == source
            && self.shadows == shadows
            && radial
                .threshold_motion_from(&self.anchor)
                .is_some_and(|motion| {
                    // Distance to a fixed AABB changes by at most the eye displacement.
                    motion + (translation - self.translation).abs() < self.margin
                })
    }

    pub(super) fn observe(
        &mut self,
        distance: f64,
        diameter: f64,
        pixels: &[u32],
        forest: Option<[f64; 2]>,
    ) {
        if !(distance.is_finite() && diameter.is_finite() && self.translation.is_finite()) {
            self.margin = 0.0;
            return;
        }
        let effective_distance = distance - self.translation;
        let radial = self.anchor;
        for boundary in pixels
            .iter()
            .filter_map(|&pixels| radial.threshold_distance(diameter, pixels))
            .chain(forest.into_iter().flatten())
        {
            // Leave the boundary to the original pixel and squared-distance tests.
            let rounding = 64.0
                * f64::EPSILON
                * (distance.abs() + self.translation.abs() + boundary.abs() + 1.0);
            self.margin = self
                .margin
                .min((effective_distance - boundary).abs() - rounding);
        }
    }
}

#[cfg(feature = "tracy")]
pub(super) fn trace_spatial_groups() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MUNDUS_BINDING_SPATIAL_TRACY").as_deref() == Ok("1"))
}

#[derive(Default)]
pub(super) struct BindingWakeups {
    slots: HashMap<usize, SlotBinding>,
    slot_revision: u64,
    changed: HashSet<usize>,
    demand_revision: Option<u64>,
    material_epoch: u64,
    changed_materials: Vec<AssetId<StandardMaterial>>,
}

#[derive(Default)]
struct SlotBinding {
    selected: Option<(Tier, AssetId<Mesh>, Option<DrawLodSelection>)>,
    representations: Vec<AssetId<Mesh>>,
    revision: Option<NonZeroU64>,
}

impl BindingWakeups {
    pub(super) fn collect(
        &mut self,
        demand: &PlacementDemand,
        geometry: &MeshStream,
        materials: LodMaterialReadiness<'_>,
        bindings: &mut HashMap<usize, Option<MeshSlotBinding>>,
    ) -> usize {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.geometry.binding_dependencies").entered();
        self.changed.clear();
        self.changed_materials.clear();
        if demand.binding_views().is_none() {
            self.slots.clear();
            self.demand_revision = None;
            return 0;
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
        let old = self.demand_revision.replace(demand.aggregate_revision);
        let refresh_all = old.is_none()
            || (old != Some(demand.aggregate_revision)
                && !geometry.has_applied_placement_demand(demand.aggregate_revision));
        if refresh_all {
            self.slots.retain(|&slot, _| {
                let keep = demand.meshes.contains_key(&slot);
                if !keep {
                    self.changed.insert(slot);
                }
                keep
            });
            for &slot in demand.meshes.keys() {
                self.refresh_slot(slot, demand, geometry, bindings);
            }
            return demand.meshes.len();
        }
        let mut visited = 0;
        for &slot in geometry.binding_changes() {
            if demand.meshes.contains_key(&slot) {
                self.refresh_slot(slot, demand, geometry, bindings);
                visited += 1;
            } else if self.slots.remove(&slot).is_some() {
                self.changed.insert(slot);
            }
        }
        visited
    }

    fn refresh_slot(
        &mut self,
        slot: usize,
        demand: &PlacementDemand,
        geometry: &MeshStream,
        bindings: &mut HashMap<usize, Option<MeshSlotBinding>>,
    ) {
        let mut binding = MeshSlotBinding::selected(geometry, slot);
        let has_material_lods = geometry.has_binding_materials(slot);
        let selected = binding.as_mut().map(|binding| {
            let has_draw_lods = demand.spatial_meshes.contains(&slot)
                || has_material_lods
                || binding.forest.is_some();
            let lods = has_draw_lods.then(|| *binding.lods(geometry, slot));
            (binding.tier, binding.mesh, lods)
        });
        let previous = self.slots.entry(slot).or_default();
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
            self.slot_revision += 1;
            previous.revision = NonZeroU64::new(self.slot_revision);
        }
        bindings.insert(slot, binding);
    }

    pub(super) fn radial_slot_revision(
        &self,
        slot: usize,
        tier: Tier,
        mesh: AssetId<Mesh>,
        lods: DrawLodSelection,
    ) -> Option<NonZeroU64> {
        let current = self.slots.get(&slot)?;
        // A warm slot must witness the same mesh and complete LOD roster used
        // to calculate the cached binding and its optional detail offer.
        (current.selected == Some((tier, mesh, Some(lods))))
            .then_some(current.revision)
            .flatten()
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

    fn motion_remaining(&self, main: &TextureView, reflected: Option<&TextureView>) -> (f64, f64) {
        let (mut distance, mut chord) = main
            .motion_from(&self.main)
            .unwrap_or((f64::INFINITY, f64::INFINITY));
        if let Some((reflected, anchor)) = reflected.zip(self.reflected.as_ref()) {
            let (other_distance, other_chord) = reflected
                .motion_from(anchor)
                .unwrap_or((f64::INFINITY, f64::INFINITY));
            distance = distance.max(other_distance);
            chord = chord.max(other_chord);
        }
        (self.radius.0 - distance, self.radius.1 - chord)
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
    use crate::{SceneIndex, stream::placement_page_tests::cooked_ray_pages};
    use bevy::ecs::world::CommandQueue;
    use mundus_vfs::Vfs;
    use std::{collections::BTreeSet, sync::Arc, time::Duration};

    #[test]
    fn radial_binding_wakes_at_the_pixel_boundary_or_after_invalidation() {
        let view = |x, size| {
            TextureView::main(Transform::from_xyz(x, 0.0, 0.0), size)
                .culling_volume()
                .unwrap()
                .radial_demand()
        };
        let size = UVec2::new(900, 600);
        let radial = view(0.0, size);
        let bias = 2.0;
        let boundary = radial.threshold_distance(10.0, 30).unwrap();
        let mut sample = RadialBinding::new(radial, bias, 7, true);
        sample.observe(boundary + bias + 1.0, 10.0, &[30], None);
        assert!(sample.reusable(&view(0.25, size), bias, 7, true));
        assert!(!sample.reusable(&view(1.0, size), bias, 7, true));
        assert!(!sample.reusable(&view(0.25, size), bias + 0.8, 7, true));
        assert!(!sample.reusable(&view(0.25, size), bias, 8, true));
        assert!(!sample.reusable(&view(0.25, size), bias, 7, false));
        assert!(!sample.reusable(&view(0.25, size * 2), bias, 7, true));
    }

    #[test]
    fn radial_binding_uses_the_nearest_boundary_across_the_group() {
        let size = UVec2::new(900, 600);
        let view = |x| {
            TextureView::main(Transform::from_xyz(x, 0.0, 0.0), size)
                .culling_volume()
                .unwrap()
                .radial_demand()
        };
        let mut sample = RadialBinding::new(view(0.0), 2.0, 1, false);
        sample.observe(125., 10.0, &[], Some([100., 250.]));
        sample.observe(252.5, 10.0, &[], Some([100., 250.]));
        assert!(sample.reusable(&view(0.25), 2.0, 1, false));
        assert!(!sample.reusable(&view(0.5), 2.0, 1, false));
    }

    #[test]
    fn camera_motion_wakes_only_pages_that_reach_their_reuse_bound() {
        use mundus_world::PlacementPageId;

        let near = PlacementPageId {
            cell: [0, 0],
            shard: 0,
        };
        let far = PlacementPageId {
            cell: [1, 0],
            shard: 0,
        };
        let mut deadlines = BindingDeadlines::default();
        deadlines.schedule(near, Some((2.0, 0.1)));
        deadlines.schedule(far, Some((10.0, 0.1)));
        let mut due = BTreeSet::new();
        deadlines.advance(0.5, 0.0, &mut due);
        assert!(due.is_empty());
        deadlines.advance(1.75, 0.0, &mut due);
        assert_eq!(due, BTreeSet::from([near]));

        due.clear();
        // A page still squarely inside its old sample following reversal
        // uses the remaining margin without disturbing another page's deadline.
        deadlines.schedule(near, Some((1.5, 0.05)));
        deadlines.advance(0.25, 0.02, &mut due);
        assert!(due.is_empty());
        deadlines.remove(near);
        deadlines.advance(0.0, 0.09, &mut due);
        assert_eq!(due, BTreeSet::from([far]));
    }

    #[test]
    fn settled_binding_wakes_the_page_using_a_changed_material() {
        use super::super::Stream;

        let (_fixture, mut app, space) = cooked_ray_pages();
        let material = Assets::<StandardMaterial>::default().add(StandardMaterial::default());
        app.world_mut()
            .resource_scope(|_, mut stream: Mut<Stream>| {
                stream.static_mesh_batch_spatial_lod = true;
                let room = stream.resident.get_mut(&space).unwrap();
                let pages = room.pages.as_mut().unwrap();
                pages.main_ready_once = true;
                assert!(pages.resident.len() > 1);
                let (&target, page) = pages.resident.iter_mut().next().unwrap();
                page.draws.binding_materials.insert(material.id());

                let mut demand = PlacementDemand::default();
                let view = TextureView::main(Transform::IDENTITY, UVec2::new(900, 600));
                demand.collect(&stream, &space, &view, None, false, None);
                let room = &stream.resident[&space];
                let pages = room.pages.as_ref().unwrap();
                let mut index = BindingPages::default();
                let mut wakeups = BindingWakeups::default();
                let mut visit = BTreeSet::new();
                assert!(index.collect(room.root, pages, &demand, None, &wakeups, true, &mut visit));
                assert_eq!(visit.len(), pages.resident.len());
                for id in std::mem::take(&mut visit) {
                    index.observe(id, &pages.resident[&id]);
                }
                index.collect(room.root, pages, &demand, None, &wakeups, true, &mut visit);
                assert!(visit.is_empty());

                wakeups.changed_materials.push(material.id());
                index.collect(room.root, pages, &demand, None, &wakeups, true, &mut visit);
                assert_eq!(visit, BTreeSet::from([target]));
            });
    }

    #[test]
    fn stationary_binding_dependencies_refresh_only_changed_slots() {
        use super::super::{Stream, placement_page_tests::cooked_ray_pages};

        let (_fixture, mut app, space) = cooked_ray_pages();
        let world = app.world_mut();
        let index = world.resource::<SceneIndex>().0.clone();
        assert!(index.meshes.len() >= 2);
        let vfs = world.resource::<Stream>().vfs.clone();
        let mut geometry = MeshStream::new(vfs, index, default(), Duration::ZERO, None).unwrap();
        let mut demand = PlacementDemand::default();
        world.resource_scope(|_, mut stream: Mut<Stream>| {
            stream.static_mesh_batch_spatial_lod = true;
            demand.collect(
                &stream,
                &space,
                &TextureView::main(Transform::IDENTITY, UVec2::new(900, 600)),
                None,
                false,
                None,
            );
        });
        demand.meshes = HashMap::from([(0, Default::default()), (1, Default::default())]);
        demand.spatial_meshes.extend([0, 1]);
        let mut assets = Assets::<Mesh>::default();
        geometry.publish_test_lod(&mut assets, 0, 0);
        geometry.publish_test_lod(&mut assets, 1, 0);
        let mut wakeups = BindingWakeups::default();
        let mut bindings = HashMap::new();
        let readiness = super::super::PlacementAssets::default();
        let materials = LodMaterialReadiness {
            prepared: &readiness.ready_lod_materials,
            with_textures: &readiness.ready_textured_lod_materials,
            revisions: &readiness.lod_material_revisions,
            epoch: 0,
        };
        assert_eq!(
            wakeups.collect(&demand, &geometry, materials, &mut bindings),
            2
        );
        let radial = TextureView::main(Transform::IDENTITY, UVec2::new(900, 600))
            .culling_volume()
            .unwrap()
            .radial_demand();
        let mut samples = [0, 1].map(|slot| {
            let mut sample = RadialBinding::new(radial, 0.0, 0, false);
            let binding = bindings[&slot].as_ref().unwrap();
            let revision = wakeups.radial_slot_revision(
                slot,
                binding.tier,
                binding.mesh,
                binding.lods.unwrap(),
            );
            assert!(revision.is_some());
            sample.set_slot_revision(revision, false);
            sample
        });
        assert!(samples[0].slot_is_current(&wakeups, 0));
        assert!(samples[1].slot_is_current(&wakeups, 1));
        geometry.clear_binding_changes();
        bindings.clear();
        assert_eq!(
            wakeups.collect(&demand, &geometry, materials, &mut bindings),
            0
        );
        assert!(bindings.is_empty());

        geometry.publish_test_lod(&mut assets, 0, 0);
        assert_eq!(
            wakeups.collect(&demand, &geometry, materials, &mut bindings),
            1
        );
        assert_eq!(wakeups.changed, HashSet::from([0]));
        assert!(bindings.contains_key(&0));
        assert!(!bindings.contains_key(&1));
        assert!(!samples[0].slot_is_current(&wakeups, 0));
        assert!(samples[1].slot_is_current(&wakeups, 1));
        let binding = bindings[&0].as_ref().unwrap();
        samples[0].set_slot_revision(
            wakeups.radial_slot_revision(0, binding.tier, binding.mesh, binding.lods.unwrap()),
            false,
        );

        geometry.clear_binding_changes();
        bindings.clear();
        geometry.retire_test_lod(0, 0);
        assert_eq!(
            wakeups.collect(&demand, &geometry, materials, &mut bindings),
            1
        );
        assert_eq!(wakeups.changed, HashSet::from([0]));
        assert!(matches!(bindings.get(&0), Some(None)));
        assert!(!samples[0].slot_is_current(&wakeups, 0));
        assert!(samples[1].slot_is_current(&wakeups, 1));
    }

    #[test]
    fn late_geometry_repair_rebinds_only_released_main_pages() {
        use super::super::Stream;

        let (_fixture, mut app, space) = cooked_ray_pages();
        let world = app.world_mut();
        let index = world.resource::<SceneIndex>().0.clone();
        let vfs = world.resource::<Stream>().vfs.clone();
        let mut geometry = MeshStream::new(vfs, index, default(), Duration::ZERO, None).unwrap();
        let generation = Arc::new(());
        let mut commands = CommandQueue::default();
        world.resource_scope(|world, mut stream: Mut<Stream>| {
            let room = stream.resident.get_mut(&space).unwrap();
            let owner = room.root;
            let pages = &mut room.pages.as_mut().unwrap().resident;
            for page in pages.values_mut() {
                page.draws.forest_projection = Some(Arc::downgrade(&generation));
            }
            let released = *pages.keys().next().unwrap();
            let stale = *pages.keys().last().unwrap();
            let count = pages.len();
            assert!(count > 1);
            let mut demand = PlacementDemand::default();
            let main = TextureView::main(Transform::IDENTITY, UVec2::new(900, 600));
            demand.collect(&stream, &space, &main, None, false, None);
            stream
                .restore_main_geometry(
                    &BTreeSet::from([(owner, released), (Entity::PLACEHOLDER, stale)]),
                    &mut geometry,
                    &demand,
                    None,
                    &mut Commands::new(&mut commands, world),
                    None,
                )
                .unwrap();
            let pages = &stream.resident[&space].pages.as_ref().unwrap().resident;
            assert!(pages[&released].draws.forest_projection.is_none());
            assert_eq!(
                pages
                    .values()
                    .filter(|page| page.draws.forest_projection.is_some())
                    .count(),
                count - 1
            );
        });
    }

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
