//! Publish conservative rigid page candidates for each physical shadow map.
use std::{
    any::TypeId,
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
};

use bevy::{
    camera::{
        primitives::{Aabb, CascadesFrusta, CubemapFrusta, Frustum, Sphere},
        visibility::{NoAutoAabb, VisibleEntities},
    },
    light::{
        SimulationLightSystems,
        directional_shadow_candidates::{DirectionalShadowCandidateScopes, DirectionalShadowView},
        shadow_spatial::{
            LocalShadowMap, PairedDirectionalFrusta, PrepareShadowCasterCuts, ShadowCasterCuts,
            ShadowCasterPage, ShadowPageDomain, ShadowReceiverRegion, ShadowSpatialGeneration,
        },
    },
    math::{Affine3A, DVec3, Vec3A},
    pbr::StaticMeshInstances,
    prelude::*,
};
use mundus_world::{Bounds, PlacementPageId};

use super::{PageRoom, Stream};

/// Only the page roots with at least one verified current rigid member.
#[derive(Default)]
pub(in crate::stream) struct PageCasters {
    dirty: BTreeSet<PlacementPageId>,
    roots: BTreeMap<PlacementPageId, [Option<Entity>; 2]>,
    generation: u64,
}

impl PageCasters {
    pub(in crate::stream) fn changed(&mut self, page: PlacementPageId) {
        self.dirty.insert(page);
    }
}

pub(crate) fn install(app: &mut App) {
    app.add_systems(
        PostUpdate,
        (register, (publish, publish_local))
            .chain()
            .in_set(PrepareShadowCasterCuts),
    )
    .add_systems(
        PostUpdate,
        trace_work
            .after(SimulationLightSystems::CheckLightVisibility)
            .run_if(|| bevy::log::tracing::enabled!(bevy::log::Level::DEBUG)),
    );
}

/// Source bounds are stored as f32 extrema. Account for the center/half-extent
/// rounding of actual batch AABBs. Ancestor padding is componentwise at least
/// that of every child, so a member admitted at a leaf fits all ancestors.
fn envelope(bounds: Bounds) -> Option<(DVec3, DVec3)> {
    let lo = Vec3::from_array(bounds.min).as_dvec3();
    let hi = Vec3::from_array(bounds.max).as_dvec3();
    if !lo.is_finite() || !hi.is_finite() || !lo.cmple(hi).all() {
        return None;
    }
    let padding = lo.abs().max(hi.abs()).max(DVec3::ONE) * (32. * f64::from(f32::EPSILON));
    Some((lo - padding, hi + padding))
}

fn contains(envelope: (DVec3, DVec3), caster: &Aabb) -> bool {
    let center = caster.center.as_dvec3();
    let half = caster.half_extents.as_dvec3();
    half.cmpge(DVec3::ZERO).all()
        && (center - half).cmpge(envelope.0).all()
        && (center + half).cmple(envelope.1).all()
}

/// Reuse each light type's stock OBB/frustum near-plane policy. Round
/// the enclosing box outwards after converting its center back to f32.
#[cfg(test)]
fn lanes(bounds: Bounds, mask: u8, frusta: &[Frustum], sphere: Option<&Sphere>) -> u8 {
    lanes_for_receivers(bounds, mask, frusta, sphere, None)
}

// Main C3 authority is available only for an exactly four-cascade view. The
// next traversal bit carries an enclosing receiver proof through its subtree.
const INSIDE_C3: u8 = 1 << 4;

fn lanes_for_receivers(
    bounds: Bounds,
    mask: u8,
    frusta: &[Frustum],
    sphere: Option<&Sphere>,
    receivers: Option<(&dyn ShadowReceiverRegion, &Cell<usize>)>,
) -> u8 {
    let Some((lo, hi)) = envelope(bounds) else {
        return mask;
    };
    if let Some(sphere) = sphere {
        // A stock sphere/OBB test accepts when the member center is within
        // range + its projected half extent. Every certified member center lies
        // in this box, and its half diagonal is no greater than the box's.
        // Use f64 and retain the stock path if f32 dot products could overflow.
        let light = sphere.center.as_dvec3();
        let distance = (lo - light).max(light - hi).max(DVec3::ZERO).length();
        let extent = (hi - lo).length() * 0.5;
        let limit = f64::from(sphere.radius) + extent;
        let magnitude = (hi - light)
            .abs()
            .max((lo - light).abs())
            .max_element()
            .max(limit);
        if magnitude < f64::from(f32::MAX).sqrt() * 0.25
            && distance > limit + magnitude.max(1.) * (32. * f64::from(f32::EPSILON))
        {
            return 0;
        }
    }
    let center = ((lo + hi) * 0.5).as_vec3a();
    let extent = (center.as_dvec3() - lo)
        .max(hi - center.as_dvec3())
        .as_vec3a();
    let half_extents = Vec3A::new(extent.x.next_up(), extent.y.next_up(), extent.z.next_up());
    if !center.is_finite() || !half_extents.is_finite() {
        return mask;
    }
    let bounds = Aabb {
        center,
        half_extents,
    };
    let interior = receivers.is_some() && mask & INSIDE_C3 != 0;
    let mut surviving = if receivers.is_some() {
        mask & !INSIDE_C3
    } else {
        mask
    };
    for (i, frustum) in frusta.iter().enumerate() {
        if mask & (1 << i) != 0
            && !frustum.intersects_obb(&bounds, &Affine3A::IDENTITY, sphere.is_some(), true)
        {
            surviving &= !(1 << i);
        }
    }
    if surviving & (1 << 3) != 0
        && let Some((region, rejected)) = receivers
    {
        if interior {
            surviving |= INSIDE_C3;
        } else if region.outside(&bounds) {
            rejected.set(rejected.get() + 1);
            surviving &= !(1 << 3);
        } else if region.contains(&bounds) {
            surviving |= INSIDE_C3;
        }
    }
    surviving
}

pub(super) fn register(
    mut commands: Commands,
    mut stream: ResMut<Stream>,
    draws: Query<(
        Option<&Aabb>,
        Option<&GlobalTransform>,
        Has<NoAutoAabb>,
        Has<StaticMeshInstances>,
        Option<&ShadowCasterPage>,
        Has<MeshMaterial3d<StandardMaterial>>,
        Has<bevy::mesh::skinning::SkinnedMesh>,
        Has<bevy::mesh::morph::MorphWeights>,
    )>,
) {
    if !stream.resident.values().any(|room| {
        room.pages
            .as_ref()
            .is_some_and(|p| !p.spatial.dirty.is_empty())
    }) {
        return;
    }
    for room in stream.resident.values_mut() {
        let Some(pages) = room.pages.as_mut() else {
            continue;
        };
        if pages.spatial.dirty.is_empty() {
            continue;
        }
        for id in std::mem::take(&mut pages.spatial.dirty) {
            let previous = pages.spatial.roots.remove(&id).unwrap_or_default();
            let mut current = [None; 2];
            if let Some(page) = pages.resident.get(&id) {
                // update_authoring refits the BVH before replacing the active draws.
                // The old raster remains stock until this revision is ready.
                let page_bounds = pages
                    .source
                    .index_of(id)
                    .map(|i| pages.source.descriptor(i))
                    .filter(|descriptor| descriptor.revision == page.revision)
                    .and_then(|descriptor| envelope(descriptor.bounds));
                for (slot, (section, preparation)) in current.iter_mut().zip(page.sections()) {
                    let allowed = page_bounds.filter(|_| preparation.ready());
                    let root = section.root;
                    let first = section.static_draws.start;
                    let count = section.static_draws.counts.len();
                    for &(entity, _, _) in &section.assets[first..first + count] {
                        let Ok((
                            bounds,
                            transform,
                            fixed,
                            instances,
                            owner,
                            standard,
                            skinned,
                            morphed,
                        )) = draws.get(entity)
                        else {
                            continue;
                        };
                        let eligible = standard
                            && !skinned
                            && !morphed
                            && fixed
                            && instances
                            && transform.is_some_and(|t| t.affine() == Affine3A::IDENTITY)
                            && bounds
                                .zip(allowed)
                                .is_some_and(|(b, limit)| contains(limit, b));
                        if eligible {
                            *slot = Some(root);
                            if owner.is_none_or(|o| o.0 != root) {
                                commands.entity(entity).insert(ShadowCasterPage(root));
                            }
                        } else if owner.is_some_and(|o| o.0 == root) {
                            commands.entity(entity).remove::<ShadowCasterPage>();
                        }
                    }
                    if slot.is_some() && !previous.contains(slot) {
                        commands.entity(root).insert(ShadowPageDomain(room.root));
                    }
                }
            }
            for root in previous.into_iter().flatten() {
                if !current.contains(&Some(root))
                    && let Ok(mut entity) = commands.get_entity(root)
                {
                    entity.try_remove::<ShadowPageDomain>();
                }
            }
            if current.iter().any(Option::is_some) {
                pages.spatial.roots.insert(id, current);
            }
        }
        pages.spatial.generation = pages
            .spatial
            .generation
            .checked_add(1)
            .expect("shadow spatial generation exhausted");
        commands
            .entity(room.root)
            .insert(ShadowSpatialGeneration(pages.spatial.generation));
    }
}

impl PageRoom {
    fn current_domain(&self, root: Entity, transforms: &Query<&GlobalTransform>) -> bool {
        !self.spatial.roots.is_empty()
            && transforms
                .get(root)
                .is_ok_and(|t| t.affine() == Affine3A::IDENTITY)
    }

    fn shadow_cut(
        &self,
        frusta: &[Frustum],
        sphere: Option<&Sphere>,
        receivers: Option<&dyn ShadowReceiverRegion>,
    ) -> (Vec<(Entity, u8)>, Vec<Entity>, usize) {
        let mut interior = Vec::new();
        let mut selected = Vec::new();
        let rejected = self.visit_shadow_pages(frusta, sphere, receivers, |page, lanes, inside| {
            if inside {
                interior.push(page);
            }
            selected.push((page, lanes));
        });
        (selected, interior, rejected)
    }

    fn visit_shadow_pages(
        &self,
        frusta: &[Frustum],
        sphere: Option<&Sphere>,
        receivers: Option<&dyn ShadowReceiverRegion>,
        mut visit: impl FnMut(Entity, u8, bool),
    ) -> usize {
        let rejected = Cell::new(0);
        let mask = ((1u16 << frusta.len()) - 1) as u8;
        self.index.visit_lanes(
            mask,
            |bounds, mask| {
                lanes_for_receivers(
                    bounds,
                    mask,
                    frusta,
                    sphere,
                    receivers.map(|r| (r, &rejected)),
                )
            },
            |i| self.source.descriptor(i).bounds,
            |i, mask| {
                if let Some(sections) = self.spatial.roots.get(&self.source.descriptor(i).id) {
                    let interior = receivers.is_some() && mask & INSIDE_C3 != 0;
                    let lanes = if interior { mask & !INSIDE_C3 } else { mask };
                    for &root in sections.iter().flatten() {
                        visit(root, lanes, interior);
                    }
                }
                true
            },
        );
        rejected.get()
    }
}

pub(crate) fn publish(
    mut early: Option<ResMut<crate::render::gpu_frame_timing::EarlyC3>>,
    stream: Res<Stream>,
    transforms: Query<&GlobalTransform>,
    lights: Query<(
        Entity,
        &DirectionalLight,
        &CascadesFrusta,
        Option<&bevy::light::Cascades>,
    )>,
    mut cuts: ResMut<ShadowCasterCuts>,
) {
    for room in stream.resident.values() {
        let Some(pages) = room.pages.as_ref() else {
            continue;
        };
        if !pages.current_domain(room.root, &transforms) {
            continue;
        }
        for (light, sun, cascades, fits) in &lights {
            if !sun.shadow_maps_enabled {
                continue;
            }
            for (&camera, frusta) in &cascades.frusta {
                if !(1..=8).contains(&frusta.len()) {
                    continue;
                }
                if let Some(pair) =
                    fits.and_then(|fits| PairedDirectionalFrusta::current(camera, fits, cascades))
                    && !early
                        .as_deref()
                        .and_then(|e| e.region.as_ref())
                        .is_some_and(|(view, _)| {
                            view.light == light && pair.eyes.contains(&view.camera)
                        })
                {
                    if camera == pair.eyes[0] {
                        let mut logical = [Vec::new(), Vec::new()];
                        pages.visit_shadow_pages(&pair.frusta, None, None, |root, mask, _| {
                            for (hits, lanes) in logical.iter_mut().zip(pair.eye_masks(mask)) {
                                if lanes != 0 {
                                    hits.push((root, lanes));
                                }
                            }
                        });
                        for (camera, hits) in pair.eyes.into_iter().zip(logical) {
                            cuts.publish_directional(
                                DirectionalShadowView { camera, light },
                                &cascades.frusta[&camera],
                                room.root,
                                pages.spatial.generation,
                                hits,
                            );
                        }
                    }
                    continue;
                }
                let view = DirectionalShadowView { camera, light };
                let region = early
                    .as_deref()
                    .and_then(|early| early.region.as_ref())
                    .filter(|(owner, _)| *owner == view && frusta.len() == 4)
                    .map(|(_, region)| region.clone());
                let (hits, interior, rejected) = pages.shadow_cut(frusta, None, region.as_deref());
                let published = cuts.publish_directional(
                    view,
                    frusta,
                    room.root,
                    pages.spatial.generation,
                    hits,
                );
                if published && let Some(region) = region {
                    cuts.set_directional_receiver(view, 3, region, interior);
                    if let Some(early) = early.as_mut() {
                        early.applied = true;
                        early.rejected_bounds += rejected;
                    }
                }
            }
        }
    }
}

/// Cluster assignment has already selected the physical lights used by cameras.
fn publish_local(
    stream: Res<Stream>,
    transforms: Query<&GlobalTransform>,
    visible: Query<&VisibleEntities>,
    points: Query<(&PointLight, &GlobalTransform, &CubemapFrusta)>,
    spots: Query<(&SpotLight, &GlobalTransform, &Frustum)>,
    mut cuts: ResMut<ShadowCasterCuts>,
    mut checked: Local<bevy::ecs::entity::EntityHashSet>,
) {
    checked.clear();
    let mut publish = |map, frusta: &[Frustum], pose: &GlobalTransform, range| {
        let sphere = Sphere {
            center: pose.translation().into(),
            radius: range,
        };
        for room in stream.resident.values() {
            if let Some(pages) = &room.pages
                && pages.current_domain(room.root, &transforms)
            {
                cuts.publish_local(
                    map,
                    frusta,
                    &sphere,
                    room.root,
                    pages.spatial.generation,
                    pages.shadow_cut(frusta, Some(&sphere), None).0,
                );
            }
        }
    };
    for view in &visible {
        for &light in view.get(TypeId::of::<bevy::light::cluster::ClusterVisibilityClass>()) {
            if !checked.insert(light) {
                continue;
            }
            if let Ok((point, pose, faces)) = points.get(light)
                && point.shadow_maps_enabled
            {
                publish(
                    LocalShadowMap::Point(light),
                    &faces.frusta,
                    pose,
                    point.range,
                );
            }
            if let Ok((spot, pose, frustum)) = spots.get(light)
                && spot.shadow_maps_enabled
            {
                publish(
                    LocalShadowMap::Spot(light),
                    std::slice::from_ref(frustum),
                    pose,
                    spot.range,
                );
            }
        }
    }
}

fn trace_work(
    lights: Query<(
        Entity,
        &CascadesFrusta,
        &bevy::camera::visibility::CascadesVisibleEntities,
    )>,
    frame: Option<Res<bevy::diagnostic::FrameCount>>,
    stats: Res<DirectionalShadowCandidateScopes>,
    local: Res<ShadowCasterCuts>,
    local_lights: Query<
        (Entity, Has<PointLight>, Has<SpotLight>),
        Or<(With<PointLight>, With<SpotLight>)>,
    >,
) {
    for (entity, point, spot) in &local_lights {
        for map in [
            point.then_some(LocalShadowMap::Point(entity)),
            spot.then_some(LocalShadowMap::Spot(entity)),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(work) = local.local_work(map) {
                debug!(
                    ?map,
                    hit_pages = work.hit_pages,
                    fallback_pages = work.fallback_pages,
                    member_visits = work.member_visits,
                    stock_visits = work.stock_visits,
                    frustum_tests = work.frustum_tests,
                    "local page caster work"
                );
            }
        }
    }
    for (light, cascades, visible) in &lights {
        for &camera in cascades.frusta.keys() {
            if let Some(work) = stats.stats(DirectionalShadowView { camera, light }) {
                debug!(
                    ?camera,
                    ?light,
                    frame = frame.as_ref().map(|f| f.0),
                    c2 = visible
                        .entities
                        .get(&camera)
                        .and_then(|lists| lists.get(2))
                        .map(|list| list.entities.len()),
                    c3 = visible
                        .entities
                        .get(&camera)
                        .and_then(|lists| lists.get(3))
                        .map(|list| list.entities.len()),
                    traversal_us = work.traversal_us,
                    hit_pages = work.spatial_hit_pages,
                    fallback_pages = work.spatial_fallback_pages,
                    member_visits = work.spatial_member_visits,
                    stock_visits = work.stock_visits,
                    frustum_tests = work.frustum_tests,
                    paired = work.paired,
                    paired_frustum_reuses = work.paired_frustum_reuses,
                    receiver_tests = work.receiver_tests,
                    regional_deferred_groups = work.regional_deferred_groups,
                    receiver_rejected = work.receiver_rejected,
                    "directional page caster work"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{
        placement_page_tests::{cooked_viewer_placements, until},
        placement_pages::publish_test_page,
    };
    use bevy::{
        camera::visibility::{
            CascadesVisibleEntities, InheritedVisibility, NoFrustumCulling, ViewVisibility,
        },
        ecs::system::RunSystemOnce,
        light::check_dir_light_mesh_visibility,
        shape::{HalfSpace, ViewFrustum},
        transform::{TransformPlugin, TransformSystems},
    };
    use mundus_world::{Placement, Pose};

    fn frustum(x: f32) -> Frustum {
        Frustum(ViewFrustum {
            half_spaces: [
                Vec4::new(1., 0., 0., 4. - x),
                Vec4::new(-1., 0., 0., 4. + x),
                Vec4::new(0., 1., 0., 4.),
                Vec4::new(0., -1., 0., 4.),
                Vec4::new(0., 0., -1., -5.),
                Vec4::new(0., 0., 1., 100.),
            ]
            .map(HalfSpace::new),
        })
    }

    #[test]
    fn receiver_rejection_removes_only_the_far_cascade_lane() {
        struct PositiveX;
        impl ShadowReceiverRegion for PositiveX {
            fn outside(&self, bounds: &Aabb) -> bool {
                bounds.max().x < 0.
            }
            fn contains(&self, bounds: &Aabb) -> bool {
                bounds.min().x > 0.
            }
        }
        let common = [frustum(0.); 4];
        let left = Bounds {
            min: [-2., 0., 0.],
            max: [-1., 1., 1.],
        };
        let right = Bounds {
            min: [1., 0., 0.],
            max: [2., 1., 1.],
        };
        assert_eq!(
            lanes_for_receivers(right, 15, &common, None, Some((&PositiveX, &Cell::new(0)))),
            15 | INSIDE_C3
        );
        let crosses = Bounds {
            max: [1., 1., 1.],
            ..left
        };
        assert_eq!(
            lanes_for_receivers(left, 15, &common, None, Some((&PositiveX, &Cell::new(0)))),
            7
        );
        assert_eq!(
            lanes_for_receivers(
                crosses,
                15,
                &common,
                None,
                Some((&PositiveX, &Cell::new(0)))
            ),
            15
        );
        assert_eq!(lanes_for_receivers(left, 15, &common, None, None), 15);
    }

    #[test]
    fn rejected_subtrees_skip_descriptor_reads_and_preserve_the_remaining_cascade() {
        use std::cell::RefCell;

        let box_at = |i: usize| {
            let x = i as f32 * 100.;
            Bounds {
                min: [x - 1., 0., 0.],
                max: [x + 1., 2., 2.],
            }
        };
        let index = super::super::coverage::Index::new(32, box_at);
        let frusta = [frustum(100.), frustum(3100.)];
        let reads = RefCell::new(Vec::new());
        let mut hits = Vec::new();
        index.visit_lanes(
            3,
            |bounds, mask| lanes(bounds, mask, &frusta, None),
            |i| {
                reads.borrow_mut().push(i);
                box_at(i)
            },
            |i, mask| {
                hits.push((i, mask));
                true
            },
        );
        assert_eq!(hits, [(1, 1), (31, 2)]);
        assert!(reads.borrow().iter().all(|i| !(8..24).contains(i)));
    }

    #[test]
    fn retiring_a_donor_section_preserves_the_residual_caster_domain() {
        use super::super::{ModelReclaimSection, ModelReclaimTarget, detach_model_target};
        use crate::stream::{PlacementDraws, placement_pages::DonorSection};
        use std::{num::NonZeroU64, sync::Arc};

        let (_fixture, mut app, space) =
            cooked_viewer_placements("sculpture-east", None, |_, template| {
                [100., 101.]
                    .into_iter()
                    .enumerate()
                    .map(|(i, x)| Placement {
                        id: format!("section-sculpture-{i}"),
                        pose: Pose {
                            translation: [x, 1., 3.],
                            ..Pose::IDENTITY
                        },
                        ..template.clone()
                    })
                    .collect()
            });
        app.add_plugins((bevy::app::TaskPoolPlugin::default(), TransformPlugin));
        app.world_mut().resource_mut::<Stream>().static_mesh_batch = true;
        until(&mut app, |world| {
            world
                .resource::<Stream>()
                .placement_page_source(&space)
                .is_some()
        });
        let id = app
            .world()
            .resource::<Stream>()
            .placement_page_source(&space)
            .unwrap()
            .1
            .pages()[0]
            .id;
        assert!(publish_test_page(app.world_mut(), &space, id, 8));

        let (room_root, residual, residual_draw, preparation) = {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.mark_test_view_ready(&space);
            let room = stream.resident.get_mut(&space).unwrap();
            let pages = room.pages.as_mut().unwrap();
            let page = pages.resident.get_mut(&id).unwrap();
            page.preparation = room.preparation;
            assert_eq!(page.draws.static_draws.counts, [2]);
            (
                room.root,
                page.draws.root,
                page.draws.assets[page.draws.static_draws.start].0,
                page.preparation,
            )
        };
        app.world_mut().run_schedule(PostUpdate);
        let bounds = *app.world().get::<Aabb>(residual_draw).unwrap();
        let donor = app.world_mut().spawn_empty().id();
        let incumbent = NonZeroU64::new(1).unwrap();
        let donor_draw = app
            .world_mut()
            .spawn((
                bounds,
                GlobalTransform::IDENTITY,
                MeshMaterial3d::<StandardMaterial>::default(),
                StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap(),
                ChildOf(donor),
            ))
            .id();
        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            let pages = stream
                .resident
                .get_mut(&space)
                .unwrap()
                .pages
                .as_mut()
                .unwrap();
            let page = pages.resident.get_mut(&id).unwrap();
            let mut draws = PlacementDraws::empty(donor);
            draws.static_draws.counts.push(1);
            draws
                .assets
                .push((donor_draw, None, Handle::default().id()));
            page.donor = Some(DonorSection {
                draws,
                preparation,
                protected_by: Some(incumbent),
            });
            pages.spatial.changed(id);
        }
        app.world_mut().run_system_once(register).unwrap();
        let roots = |world: &World| {
            world.resource::<Stream>().resident[&space]
                .pages
                .as_ref()
                .unwrap()
                .spatial
                .roots[&id]
        };
        assert_eq!(roots(app.world()), [Some(residual), Some(donor)]);
        assert_eq!(
            app.world().get::<ShadowCasterPage>(donor_draw).unwrap().0,
            donor
        );

        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            let other = NonZeroU64::new(2).unwrap();
            stream.acknowledge_packed_donors(room_root, other, [(id, donor)]);
            stream.acknowledge_packed_donors(room_root, incumbent, [(id, residual)]);
            let marker = |stream: &Stream| {
                stream.resident[&space].pages.as_ref().unwrap().resident[&id]
                    .donor
                    .as_ref()
                    .unwrap()
                    .protected_by
            };
            assert_eq!(marker(&stream), Some(incumbent));
            stream.acknowledge_packed_donors(room_root, incumbent, [(id, donor)]);
            assert_eq!(marker(&stream), None);
        }
        let detach_space = space.clone();
        app.world_mut()
            .run_system_once(move |mut stream: ResMut<Stream>, mut commands: Commands| {
                let target = ModelReclaimTarget {
                    id,
                    section: ModelReclaimSection::Donor,
                };
                detach_model_target(&mut stream, &detach_space, target, 1, 1, &mut commands);
            })
            .unwrap();
        app.world_mut().run_system_once(register).unwrap();
        assert_eq!(roots(app.world()), [Some(residual), None]);
        assert_eq!(
            app.world()
                .get::<ShadowCasterPage>(residual_draw)
                .unwrap()
                .0,
            residual
        );
        assert!(app.world().get_entity(donor).is_err());
        assert!(app.world().get_entity(donor_draw).is_err());
    }

    #[test]
    fn cooked_rigid_pages_match_stock_for_directional_eyes_and_local_maps() {
        let (_fixture, mut app, space) =
            cooked_viewer_placements("sculpture-east", None, |_, template| {
                [100., 101., 600., 601., 1100., 1101.]
                    .into_iter()
                    .enumerate()
                    .map(|(i, x)| Placement {
                        id: format!("shadow-sculpture-{i}"),
                        pose: Pose {
                            translation: [x, 1., 3.],
                            ..Pose::IDENTITY
                        },
                        ..template.clone()
                    })
                    .collect()
            });
        app.add_plugins((bevy::app::TaskPoolPlugin::default(), TransformPlugin))
            .init_resource::<ShadowCasterCuts>()
            .init_resource::<DirectionalShadowCandidateScopes>();
        app.world_mut().resource_mut::<Stream>().static_mesh_batch = true;
        until(&mut app, |w| {
            w.resource::<Stream>()
                .placement_page_source(&space)
                .is_some()
        });
        let ids: Vec<_> = app
            .world()
            .resource::<Stream>()
            .placement_page_source(&space)
            .unwrap()
            .1
            .pages()
            .iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids.len(), 3);
        for &id in &ids {
            assert!(publish_test_page(app.world_mut(), &space, id, 8));
        }
        let (room, entities) = {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.mark_test_view_ready(&space);
            let room = stream.resident.get_mut(&space).unwrap();
            let pages = room.pages.as_mut().unwrap();
            let ents = ids
                .iter()
                .map(|id| {
                    let p = pages.resident.get_mut(id).unwrap();
                    p.preparation = room.preparation;
                    assert_eq!(p.draws.static_draws.counts, [2]);
                    p.draws.assets[p.draws.static_draws.start].0
                })
                .collect::<Vec<_>>();
            (room.root, ents)
        };
        app.world_mut().run_schedule(PostUpdate);
        for &e in &entities {
            app.world_mut()
                .entity_mut(e)
                // The headless fixture does not install VisibilityPlugin,
                // which normally adds visibility components to Mesh3d.
                .insert((
                    Mesh3d::default(),
                    InheritedVisibility::VISIBLE,
                    ViewVisibility::default(),
                ))
                .remove::<NoFrustumCulling>();
        }
        let eye = app.world_mut().spawn_empty().id();
        let mirror = app.world_mut().spawn_empty().id();
        let layers = app
            .world()
            .get::<bevy::camera::visibility::RenderLayers>(entities[0])
            .unwrap()
            .clone();
        let point = app
            .world_mut()
            .spawn((
                PointLight {
                    range: 25.,
                    shadow_maps_enabled: true,
                    ..default()
                },
                GlobalTransform::from_translation(Vec3::new(600., 1., 15.)),
                Transform::from_xyz(600., 1., 15.),
                ViewVisibility::VISIBLE,
                layers.clone(),
            ))
            .id();
        let spot = app
            .world_mut()
            .spawn((
                SpotLight {
                    range: 25.,
                    shadow_maps_enabled: true,
                    ..default()
                },
                GlobalTransform::from_translation(Vec3::new(100., 1., 15.)),
                Transform::from_xyz(100., 1., 15.),
                ViewVisibility::VISIBLE,
                layers.clone(),
            ))
            .id();
        for camera in [eye, mirror] {
            let mut visible = VisibleEntities::default();
            for light in [point, spot] {
                visible.push(
                    light,
                    TypeId::of::<bevy::light::cluster::ClusterVisibilityClass>(),
                );
            }
            app.world_mut().entity_mut(camera).insert(visible);
        }
        app.world_mut()
            .run_system_once(bevy::light::update_point_light_frusta)
            .unwrap();
        app.world_mut()
            .run_system_once(bevy::light::update_spot_light_frusta)
            .unwrap();
        app.world_mut()
            .run_system_once(bevy::light::check_point_light_mesh_visibility)
            .unwrap();
        let local_lists = |world: &World| {
            use bevy::camera::visibility::{CubemapVisibleEntities, VisibleMeshEntities};
            let cube = world.get::<CubemapVisibleEntities>(point).unwrap();
            let mut lists = cube
                .iter()
                .map(|face| face.entities.clone())
                .collect::<Vec<_>>();
            lists.push(
                world
                    .get::<VisibleMeshEntities>(spot)
                    .unwrap()
                    .entities
                    .clone(),
            );
            lists
        };
        let local_stock = local_lists(app.world());
        assert!(
            local_stock[..6]
                .iter()
                .any(|face| face.contains(&entities[1]))
        );
        assert!(local_stock[6].contains(&entities[0]));

        let sun = app
            .world_mut()
            .spawn((
                DirectionalLight {
                    shadow_maps_enabled: true,
                    ..default()
                },
                CascadesFrusta {
                    frusta: [
                        (
                            eye,
                            vec![frustum(100.), frustum(600.), frustum(100.), frustum(600.)],
                        ),
                        (mirror, vec![frustum(600.); 4]),
                    ]
                    .into_iter()
                    .collect(),
                },
                ViewVisibility::VISIBLE,
                layers,
            ))
            .id();
        let lists = |w: &World| {
            [eye, mirror].map(|cam| {
                w.get::<CascadesVisibleEntities>(sun).unwrap().entities[&cam]
                    .iter()
                    .map(|list| {
                        let mut entities = list.entities.clone();
                        entities.sort_unstable();
                        entities
                    })
                    .collect::<Vec<_>>()
            })
        };
        app.world_mut()
            .run_system_once(check_dir_light_mesh_visibility)
            .unwrap();
        let stock = lists(app.world());
        assert!(stock[0][0].contains(&entities[0]) && stock[1][0].contains(&entities[1]));
        assert!(!frustum(100.).intersects_obb(
            app.world().get::<Aabb>(entities[0]).unwrap(),
            &Affine3A::IDENTITY,
            true,
            true
        ));
        app.configure_sets(
            PostUpdate,
            PrepareShadowCasterCuts
                .after(TransformSystems::Propagate)
                .before(SimulationLightSystems::CheckLightVisibility),
        );
        install(&mut app);
        app.add_systems(
            PostUpdate,
            (
                check_dir_light_mesh_visibility,
                bevy::light::check_point_light_mesh_visibility,
            )
                .in_set(SimulationLightSystems::CheckLightVisibility),
        );
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(lists(app.world()), stock);
        assert_eq!(local_lists(app.world()), local_stock);
        for map in [LocalShadowMap::Point(point), LocalShadowMap::Spot(spot)] {
            let work = app
                .world()
                .resource::<ShadowCasterCuts>()
                .local_work(map)
                .unwrap();
            assert_eq!(
                (work.member_visits, work.hit_pages, work.fallback_pages),
                (1, 1, 0)
            );
        }
        assert!(
            entities
                .iter()
                .all(|&e| app.world().get::<ShadowCasterPage>(e).is_some())
        );
        let stats = app.world().resource::<DirectionalShadowCandidateScopes>();
        for (camera, hits) in [(eye, 2), (mirror, 1)] {
            let s = stats
                .stats(DirectionalShadowView { camera, light: sun })
                .unwrap();
            assert_eq!(
                (
                    s.spatial_hit_pages,
                    s.spatial_member_visits,
                    s.spatial_fallback_pages
                ),
                (hits, hits, 0)
            );
        }
        let generation = app.world().get::<ShadowSpatialGeneration>(room).unwrap().0;
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(
            app.world().get::<ShadowSpatialGeneration>(room).unwrap().0,
            generation
        );

        // Feed the real page index four independent near lanes and two fitted far lanes.
        // No published cuts remain after the previous visibility check, so the first
        // pass supplies the stock reference for these exact camera frusta.
        app.world_mut()
            .get_mut::<CascadesFrusta>(sun)
            .unwrap()
            .frusta
            .get_mut(&mirror)
            .unwrap()[2] = frustum(100.);
        let maps = [(eye, mirror), (mirror, eye)].map(|(camera, peer)| {
            let mut cascades = vec![bevy::light::cascade::Cascade::default(); 4];
            for far in &mut cascades[2..] {
                far.shared_with = Some(peer);
            }
            (camera, cascades)
        });
        app.world_mut()
            .entity_mut(sun)
            .insert(bevy::light::Cascades {
                cascades: maps.into_iter().collect(),
            });
        app.world_mut()
            .run_system_once(check_dir_light_mesh_visibility)
            .unwrap();
        let fitted_stock = lists(app.world());
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(lists(app.world()), fitted_stock);
        let stats = app.world().resource::<DirectionalShadowCandidateScopes>();
        let work = [eye, mirror].map(|camera| {
            stats
                .stats(DirectionalShadowView { camera, light: sun })
                .unwrap()
        });
        assert!(work.iter().all(|s| s.paired));
        assert_eq!(
            work.iter().map(|s| s.spatial_member_visits).sum::<usize>(),
            2
        );
        assert_eq!(
            work.iter().map(|s| s.spatial_fallback_pages).sum::<usize>(),
            0
        );
    }
}
