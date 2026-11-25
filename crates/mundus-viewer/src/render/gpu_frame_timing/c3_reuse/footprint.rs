//! Measure rigid C3 inputs whose whole authored bounds miss the current receivers.
//! No depth limit toward the sun: an arbitrarily distant up-sun blocker may contribute.
use super::*;
use crate::render::shadow_lod::near_receiver::{NearCaster, NearReceiverRefinement};
use bevy::light::shadow_spatial::{ProjectedShadowReceivers, ShadowReceiverRegion};
use bevy::{
    app::SubApp,
    camera::{
        MainPassResolutionOverride,
        primitives::Aabb,
        visibility::{CascadesVisibleEntities, NoAutoAabb, NoFrustumCulling},
    },
    ecs::entity::EntityHashSet,
    math::{Affine3A, DVec3},
    mesh::{morph::MorphWeights, skinning::SkinnedMesh},
    render::{
        camera::TemporalJitter,
        sync_world::{MainEntity, RenderEntity},
        view::{RenderExtractedShadowMapVisibleEntities, collect_visible_cpu_culled_entities},
    },
};
use std::any::TypeId;

#[derive(Resource, Default)]
pub(in super::super) struct FootprintSample {
    pub(in super::super) view: Option<RetainedViewEntity>,
    pub(in super::super) outside: EntityHashSet,
    pub(in super::super) tested: u32,
    pub(in super::super) cpu: std::time::Duration,
    pub(in super::super) filtered: u32,
    capture_frame: Option<u64>,
}

#[derive(Resource, Default)]
pub(super) struct Culling {
    filtered: Vec<(Entity, MainEntity)>,
    restore: Option<(Entity, RetainedViewEntity)>,
}

impl Culling {
    fn substitute(
        &mut self,
        entities: &mut Vec<(Entity, MainEntity)>,
        outside: &EntityHashSet,
    ) -> u32 {
        self.filtered.clear();
        self.filtered.extend(
            entities
                .iter()
                .copied()
                .filter(|(_, main)| !outside.contains(&main.id())),
        );
        let removed = entities.len() - self.filtered.len();
        std::mem::swap(&mut self.filtered, entities);
        removed as u32
    }
}

fn sampling_margin(g: &Geometry, texel: f32) -> f64 {
    // Full Gaussian footprint on both axes, receiver normal/depth bias, and native jitter.
    f64::from(texel) * (3. + f64::from(g.owner.normal_bias.abs())) * std::f64::consts::SQRT_2
        + f64::from(g.owner.depth_bias.abs())
        + f64::from(g.pixel_guard_m)
}

pub(super) fn ordinary_receivers(g: &Geometry) -> Option<ProjectedShadowReceivers> {
    ProjectedShadowReceivers::new(
        &g.corners,
        (g.owner.rotation * Vec3::Z).as_dvec3(),
        sampling_margin(g, g.texel),
    )
}

pub(super) fn guarded_receivers(
    g: &Geometry,
    guard_texels: f32,
) -> Option<ProjectedShadowReceivers> {
    let sampling = sampling_margin(g, g.stock_texel);
    let guard = f64::from(guard_texels) * f64::from(g.stock_texel);
    let region = ProjectedShadowReceivers::from_projection(&g.corners, g.stock, sampling + guard)?;
    region
        .covers_receivers(&g.corners, sampling)
        .then_some(region)
}

// Only the narrow near-tier nomination also limits downstream depth. The retained
// producer certificate always remains unbounded along the physical shadow ray.
struct NearReceivers {
    projected: ProjectedShadowReceivers,
    origin: DVec3,
    depth: DVec3,
    minimum: f64,
}

impl NearReceivers {
    fn new(g: &Geometry) -> Option<Self> {
        if g.stock.row(3) != Vec4::W {
            return None;
        }
        let depth = g.stock.row(2).truncate().as_dvec3().try_normalize()?;
        let origin = g.corners[0].as_dvec3();
        let receiver_min = g
            .corners
            .iter()
            .map(|corner| depth.dot(corner.as_dvec3() - origin))
            .fold(f64::INFINITY, f64::min);
        let bias =
            f64::from(g.owner.normal_bias.abs()) * f64::from(g.texel) * std::f64::consts::SQRT_2
                + f64::from(g.owner.depth_bias.abs())
                + f64::from(g.pixel_guard_m);
        Some(Self {
            projected: ordinary_receivers(g)?,
            origin,
            depth,
            minimum: receiver_min - bias,
        })
    }

    fn outside(&self, aabb: &Aabb) -> bool {
        let center = aabb.center.as_dvec3();
        let half = aabb.half_extents.as_dvec3();
        let pad = 64.
            * f64::from(f32::EPSILON)
            * (center.abs() + self.origin.abs() + half + DVec3::ONE).element_sum();
        self.projected.outside(aabb)
            || self.depth.dot(center - self.origin) + self.depth.abs().dot(half) + pad
                < self.minimum
    }
}

fn interior_corners(corners: [Vec3; 8], stock: [f32; 2], near: [f32; 2]) -> Option<[Vec3; 8]> {
    let [first, last] = stock.map(f64::from);
    let [start, end] = near.map(f64::from);
    if !(first.is_finite() && last.is_finite() && first < start && start < end && end < last) {
        return None;
    }
    let weights = [
        (start - first) / (last - first),
        (end - first) / (last - first),
    ];
    Some(std::array::from_fn(|i| {
        let ray = i & 3;
        corners[ray]
            .as_dvec3()
            .lerp(corners[ray + 4].as_dvec3(), weights[i >> 2])
            .as_vec3()
    }))
}

#[expect(
    clippy::too_many_arguments,
    clippy::type_complexity,
    reason = "Bevy injects the route, render state, and exact caster query independently"
)]
pub(super) fn sample(
    route: Extract<Option<Res<crate::route::TerrainFlightRoute>>>,
    capture: Extract<Option<Res<crate::spawn_capture::SpawnCapture>>>,
    meshes: Extract<Res<crate::geometry::MeshStream>>,
    culling: Option<Res<Culling>>,
    current: Res<Extracted>,
    scope_stats: Extract<
        Option<Res<bevy::light::directional_shadow_candidates::DirectionalShadowCandidateScopes>>,
    >,

    lights: Extract<Query<&CascadesVisibleEntities>>,
    frame: Extract<Res<bevy::diagnostic::FrameCount>>,
    materials: Extract<Option<Res<Assets<StandardMaterial>>>>,
    rigid: Extract<
        Query<
            (
                &Aabb,
                &GlobalTransform,
                Option<(
                    &RenderEntity,
                    &Mesh3d,
                    &MeshMaterial3d<StandardMaterial>,
                    &StaticMeshInstances,
                )>,
            ),
            (
                With<StaticMeshInstances>,
                With<MeshMaterial3d<StandardMaterial>>,
                With<NoAutoAabb>,
                Without<NoFrustumCulling>,
                Without<SkinnedMesh>,
                Without<MorphWeights>,
            ),
        >,
    >,
    mut out: ResMut<FootprintSample>,
    mut refinement: Option<ResMut<NearReceiverRefinement>>,
) {
    let started = std::time::Instant::now();
    out.view = None;
    out.tested = 0;
    out.filtered = 0;
    out.capture_frame = capture
        .as_ref()
        .and_then(|v| v.requested_frame())
        .filter(|frame| *frame == meshes.frame());
    out.outside.clear();
    out.cpu = Default::default();
    if let Some(refinement) = &mut refinement {
        refinement.casters.clear();
        refinement.view = None;
    }
    if current.early {
        if let Some(row) = route.as_ref().map(|route| route.recorded_rows())
            && row != 0
            && row.is_multiple_of(super::super::shadows::CADENCE)
            && let Some(g) = &current.geometry
            && let Some(camera) = g.owner.view.auxiliary_entity
            && let Some(work) = scope_stats.as_ref().and_then(|s| {
                s.stats(
                    bevy::light::directional_shadow_candidates::DirectionalShadowView {
                        camera: camera.id(),
                        light: g.owner.view.main_entity.id(),
                    },
                )
            })
        {
            let roster = lights
                .get(g.owner.view.main_entity.id())
                .ok()
                .and_then(|lists| lists.entities.get(&camera.id())?.get(3))
                .map(|list| list.entities.len());
            info!(
                frame = frame.0,
                flight_row = row,
                physical_edge = g.owner.size, roster = ?roster, rejected_bounds = current.rejected_bounds,
                interior_members = work.receiver_interior_members,
                receiver_tests = work.receiver_tests,
                receiver_rejected = work.receiver_rejected,
                member_visits = work.spatial_member_visits,
                frustum_tests = work.frustum_tests,
                "early C3 receiver visibility"
            );
        }
        return;
    }
    if culling.is_some() && !current.edge_certified {
        return;
    }
    if culling.is_none()
        && !route.as_ref().is_some_and(|route| {
            let row = route.recorded_rows();
            row != 0
                && (row.is_multiple_of(super::super::shadows::CADENCE)
                    || route.first_return_row() == Some(row))
        })
    {
        return;
    }
    let Some(g) = &current.geometry else {
        return;
    };
    let id = g.owner.view;
    let Some(groups) = lights
        .get(id.main_entity.id())
        .ok()
        .and_then(|l| l.entities.get(&id.auxiliary_entity?.id())?.get(3))
    else {
        return;
    };
    let ordinary;
    let slabs = if let Some(region) = g.caster_receiver_region.as_deref() {
        region
    } else {
        let Some(region) = ordinary_receivers(g) else {
            return;
        };
        ordinary = region;
        &ordinary
    };
    let mut near = refinement
        .as_deref_mut()
        .filter(|_| culling.is_some() && g.caster_receiver_region.is_none())
        .and_then(|refinement| {
            let mut narrow = g.clone();
            narrow.corners =
                interior_corners(g.corners, g.owner.split, refinement.policy.receiver_depth_m)?;
            let footprint = NearReceivers::new(&narrow)?;
            refinement.frame = frame.0;
            refinement.view = Some(id);
            refinement.clip = g.stock.to_cols_array().map(f32::to_bits);
            refinement.size = g.owner.size;
            refinement.bias = [g.owner.depth_bias.to_bits(), g.owner.normal_bias.to_bits()];
            refinement.texel = g.stock_texel;
            refinement.elevation = (g.owner.rotation * Vec3::Z).y.abs();
            Some((refinement, footprint))
        });
    for &entity in &groups.entities {
        if let Ok((aabb, transform, binding)) = rigid.get(entity)
            && transform.affine() == Affine3A::IDENTITY
        {
            out.tested += 1;
            if slabs.outside(aabb) {
                out.outside.insert(entity);
            } else if let Some((refinement, footprint)) = &mut near
                && refinement.casters.len() < refinement.policy.max_groups.get() as usize
                && let Some((render, mesh, material, instances)) = binding
                && refinement.ready_meshes.contains(&mesh.0.id())
                && materials
                    .as_ref()
                    .and_then(|assets| assets.get(&material.0))
                    .is_some_and(|material| material.alpha_mode == AlphaMode::Opaque)
                && aabb.center.is_finite()
                && aabb.half_extents.is_finite()
                && aabb.half_extents.min_element() >= 0.
                && !footprint.outside(aabb)
                && let Ok(count) = u32::try_from(instances.transforms().len())
            {
                refinement.casters.push(NearCaster {
                    main: entity,
                    render: render.id(),
                    mesh: mesh.0.id(),
                    material: material.0.id(),
                    poses: instances.pose_lifetime(),
                    instances: count,
                    scale: instances.max_scale(),
                });
            }
        }
    }
    out.cpu = started.elapsed();
    out.view = Some(id);
}

// Supply the exact guarded list only to Bevy's visibility differencer. The
// original extracted list may be retained when the light doesn't change. Restore
// it even at a stationary camera so a fallback or returning caster is reversible.
pub(super) fn install_culling(render: &mut SubApp) {
    render.init_resource::<Culling>().add_systems(
        Render,
        (
            filter
                .in_set(RenderSystems::PrepareAssets)
                .before(collect_visible_cpu_culled_entities),
            restore
                .in_set(RenderSystems::PrepareAssets)
                .after(collect_visible_cpu_culled_entities),
        ),
    );
}

#[expect(
    clippy::type_complexity,
    reason = "The camera query spells out the supported main-view rendering modes"
)]
fn filter(
    mut out: ResMut<FootprintSample>,
    geometry: Res<Extracted>,
    cameras: Query<
        (
            &MainEntity,
            Option<&MainPassResolutionOverride>,
            Option<&TemporalJitter>,
        ),
        (
            With<Camera3d>,
            With<NoIndirectDrawing>,
            Without<OcclusionCulling>,
        ),
    >,
    mut lights: Query<(
        Entity,
        &ExtractedDirectionalLight,
        &mut RenderExtractedShadowMapVisibleEntities,
    )>,
    mut cull: ResMut<Culling>,
) {
    let (Some(id), Some(g)) = (out.view, &geometry.geometry) else {
        return;
    };
    if !cameras.iter().any(|(main, size, jitter)| {
        Some(*main) == id.auxiliary_entity
            && size.is_none_or(|s| s.0 == g.owner.viewport)
            && jitter.is_none_or(|j| j.offset.is_finite() && j.offset.abs().max_element() <= 1.)
    }) {
        return;
    }
    let started = std::time::Instant::now();
    for (entity, light, mut visible) in &mut lights {
        if light.occlusion_culling || light.soft_shadow_size.is_some() {
            continue;
        }
        let Some(class) = visible
            .subviews
            .get_mut(&id)
            .and_then(|v| v.classes.get_mut(&TypeId::of::<Mesh3d>()))
        else {
            continue;
        };
        if out.outside.is_empty() {
            break;
        }
        out.filtered = cull.substitute(&mut class.entities, &out.outside);
        cull.restore = Some((entity, id));
        break;
    }
    out.cpu += started.elapsed();
    if let Some(frame) = out.capture_frame {
        info!(
            "spawn capture C3 receivers mesh_frame={frame} tested={} filtered={}",
            out.tested, out.filtered
        );
    }
}

fn restore(
    mut lights: Query<&mut RenderExtractedShadowMapVisibleEntities>,
    mut cull: ResMut<Culling>,
) {
    if let Some((entity, id)) = cull.restore.take()
        && let Ok(mut light) = lights.get_mut(entity)
        && let Some(class) = light
            .subviews
            .get_mut(&id)
            .and_then(|v| v.classes.get_mut(&TypeId::of::<Mesh3d>()))
    {
        std::mem::swap(&mut cull.filtered, &mut class.entities);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interior_receiver_span_rejects_leading_split_and_far_boundary() {
        let points = std::array::from_fn(|i| {
            let z = if i < 4 { 2.0 } else { 20.0 };
            Vec3::new(if i & 1 == 0 { -z } else { z }, z, -z)
        });
        for unsupported in [[1., 3.], [2., 4.], [3., 20.], [19., 21.]] {
            assert!(interior_corners(points, [2., 20.], unsupported).is_none());
        }
        let inside = interior_corners(points, [2., 20.], [3., 5.]).unwrap();
        assert_eq!(inside[0], Vec3::new(-3., 3., -3.));
        assert_eq!(inside[7], Vec3::new(5., 5., -5.));
    }

    #[test]
    fn broad_receiver_overlap_does_not_make_a_group_near() {
        let points = std::array::from_fn(|i| {
            let z = if i < 4 { 2.0 } else { 20.0 };
            Vec3::new(
                if i & 1 == 0 { -z } else { z },
                if i & 2 == 0 { -z } else { z },
                -z,
            )
        });
        let mut geometry = Geometry {
            caster_receiver_region: None,
            owner: Owner {
                view: RetainedViewEntity::new(
                    Entity::PLACEHOLDER.into(),
                    Some(Entity::PLACEHOLDER.into()),
                    3,
                ),
                viewport: UVec2::splat(1024),
                size: 1024,
                rotation: Quat::IDENTITY,
                projection: Mat4::IDENTITY,
                split: [2., 20.],
                filter: ShadowFilteringMethod::Gaussian,
                normal_bias: 0.,
                depth_bias: 0.,
            },
            corners: points,
            stock: Mat4::IDENTITY,
            producer: Mat4::IDENTITY,
            stock_texel: 0.1,
            texel: 0.1,
            pixel_guard_m: 0.1,
            margin: Vec3::ZERO,
        };
        let broad = ordinary_receivers(&geometry).unwrap();
        geometry.corners = interior_corners(points, geometry.owner.split, [3., 5.]).unwrap();
        let near = NearReceivers::new(&geometry).unwrap();
        let caster = |x, z| Aabb {
            center: Vec3::new(x, 0., z).into(),
            half_extents: Vec3::splat(0.2).into(),
        };
        assert!(!broad.outside(&caster(10., 500.)));
        assert!(near.outside(&caster(10., 500.)));
        assert!(!near.outside(&caster(2., 500.)));
        assert!(near.outside(&caster(2., -50.)));
        assert!(!near.outside(&caster(2., -5.2)));
        assert!(!broad.outside(&caster(2., -50.)));
    }

    #[test]
    fn returning_caster_and_disabled_filter_reenter_the_existing_phase() {
        use bevy::render::view::RenderVisibleEntitiesClass;
        let a = Entity::from_bits(1);
        let b = Entity::from_bits(2);
        let stock = vec![(a, MainEntity::from(a)), (b, MainEntity::from(b))];
        let mut extracted = stock.clone();
        let mut phase = RenderVisibleEntitiesClass::default();
        let mut cull = Culling::default();
        for (outside, added, removed) in [
            (None, vec![a, b], vec![]),
            (Some(a), vec![], vec![a]),
            (Some(b), vec![a], vec![b]),
            (None, vec![b], vec![]),
        ] {
            if let Some(e) = outside {
                let outside = std::iter::once(e).collect();
                assert_eq!(cull.substitute(&mut extracted, &outside), 1);
            }
            phase.prepare_for_new_frame();
            phase.update_cpu_culled_entities(&extracted);
            assert_eq!(
                phase
                    .added_entities
                    .iter()
                    .map(|v| v.1.id())
                    .collect::<Vec<_>>(),
                added
            );
            assert_eq!(
                phase
                    .removed_entities
                    .iter()
                    .map(|v| v.1.id())
                    .collect::<Vec<_>>(),
                removed
            );
            if outside.is_some() {
                std::mem::swap(&mut cull.filtered, &mut extracted);
            }
            assert_eq!(extracted, stock);
        }
    }
}
