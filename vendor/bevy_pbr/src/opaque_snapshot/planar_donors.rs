//! Receiver proof for this frame's ordinary forward and deferred planar export.
use super::PlanarWaterCapture;
use crate::{MeshMaterial3d, StandardMaterial};
use bevy_camera::{
    Camera,
    primitives::Aabb,
    visibility::{NoCpuCulling, NoFrustumCulling, VisibleEntities},
};
use bevy_core_pipeline::{
    core_3d::{AlphaMask3d, Opaque3d},
    deferred::{AlphaMask3dDeferred, Opaque3dDeferred},
};
use bevy_ecs::{
    entity::{ContainsEntity, EntityHashMap},
    prelude::*,
    system::SystemParam,
};
use bevy_math::Mat4;
use bevy_mesh::{Mesh3d, morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy_platform::time::Instant;
use bevy_render::{
    Extract, RenderApp,
    extract_component::ExtractComponent,
    render_phase::{BinnedPhaseItem, BinnedRenderPhase, ViewBinnedRenderPhases},
    view::RetainedViewEntity,
};
use bevy_transform::components::GlobalTransform;
use core::{any::TypeId, time::Duration};

/// Time available per mirror to prove that queued stock surface donors cannot
/// sample particular cascades. Incomplete proofs keep the independent shadow path.
#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct PlanarDonorBudget {
    pub max_cpu_us: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Coverage {
    Empty,
    Depth { near: f32, far: f32 },
    Unknown,
}

impl Coverage {
    fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (range, Self::Empty) | (Self::Empty, range) => range,
            (Self::Depth { near: a, far: b }, Self::Depth { near: c, far: d }) => Self::Depth {
                near: a.min(c),
                far: b.max(d),
            },
        }
    }
    pub(super) fn clip(self, near: f32, far: f32) -> Option<(f32, f32)> {
        match self {
            Self::Empty => None,
            Self::Unknown => Some((near, far)),
            Self::Depth { near: a, far: b } => {
                let bounds = (near.max(a), far.min(b));
                (bounds.0 <= bounds.1).then_some(bounds)
            }
        }
    }
}

#[derive(Resource, Default)]
pub(super) struct Donors {
    owner: Option<(Entity, u64, Mat4, Mat4)>,
    remaining: Duration,
    ranges: EntityHashMap<Coverage>,
}

/// Previous membership only prioritizes extraction. Every bound is recomputed,
/// and every mesh in the current queue must independently match.
#[derive(Resource, Default)]
pub(super) struct DonorRequests {
    owner: Option<(Entity, u64)>,
    entities: Vec<Entity>,
}

// Transform the eight corner depths of an oriented AABB via its center and
// support radius. The margin covers f32 world/view cancellation at distant origins.
fn depth_range(projection: Mat4, view_from_world: Mat4, model: Mat4, bounds: &Aabb) -> Coverage {
    if !projection.is_finite()
        || !view_from_world.is_finite()
        || !model.is_finite()
        || !bounds.center.is_finite()
        || !bounds.half_extents.is_finite()
        || bounds.half_extents.min_element() < 0.
    {
        return Coverage::Unknown;
    }
    let model_to_view = view_from_world.as_dmat4() * model.as_dmat4();
    let row = -model_to_view.row(2);
    let center = row.dot(bounds.center.as_dvec3().extend(1.));
    let radius = row.truncate().abs().dot(bounds.half_extents.as_dvec3());
    let world_scale = view_from_world.w_axis.truncate().abs().max_element() as f64
        + model.w_axis.truncate().abs().max_element() as f64;
    let guard = 64. * f32::EPSILON as f64 * (1. + world_scale + center.abs() + radius);
    // Reject only if all eight corners lie strictly beyond one raster halfspace.
    // In particular include the producer's actual oblique near plane.
    let p = projection.as_dmat4();
    let c = p * model_to_view;
    for (plane, normal) in [
        (c.row(3) + c.row(0), p.row(3) + p.row(0)),
        (c.row(3) - c.row(0), p.row(3) - p.row(0)),
        (c.row(3) + c.row(1), p.row(3) + p.row(1)),
        (c.row(3) - c.row(1), p.row(3) - p.row(1)),
        (c.row(3) - c.row(2), p.row(3) - p.row(2)),
        (c.row(2), p.row(2)),
    ] {
        let support = plane.dot(bounds.center.as_dvec3().extend(1.))
            + plane.truncate().abs().dot(bounds.half_extents.as_dvec3());
        let epsilon = guard * (1. + normal.truncate().abs().element_sum())
            + 64.
                * f32::EPSILON as f64
                * (1.
                    + plane.abs().dot(
                        (bounds.center.abs() + bounds.half_extents)
                            .as_dvec3()
                            .extend(1.),
                    ));
        if support < -epsilon {
            return Coverage::Empty;
        }
    }
    let near = (center - radius - guard) as f32;
    let far = (center + radius + guard) as f32;
    if near.is_finite() && far.is_finite() {
        Coverage::Depth { near, far }
    } else {
        Coverage::Unknown
    }
}

pub(super) fn extract(
    mut out: ResMut<Donors>,
    requests: Res<DonorRequests>,
    cameras: Extract<
        Query<(
            Entity,
            &Camera,
            &GlobalTransform,
            &VisibleEntities,
            &PlanarWaterCapture,
            &PlanarDonorBudget,
        )>,
    >,
    meshes: Extract<
        Query<
            (&Aabb, &GlobalTransform),
            (
                With<MeshMaterial3d<StandardMaterial>>,
                Without<SkinnedMesh>,
                Without<MeshMorphWeights>,
                Without<NoCpuCulling>,
                Without<NoFrustumCulling>,
            ),
        >,
    >,
    #[cfg(feature = "meshlet")] meshlets: Extract<Query<(), With<crate::meshlet::MeshletMesh3d>>>,
) {
    out.ranges.clear();
    out.owner = None;
    let Ok((entity, camera, pose, visible, capture, budget)) = cameras.single() else {
        return;
    };
    // Meshlet shading writes outside the four ordinary mesh queues.
    #[cfg(feature = "meshlet")]
    if !meshlets.is_empty() {
        return;
    }
    let started = Instant::now();
    let limit = Duration::from_micros(budget.max_cpu_us as u64);
    let transform = pose.to_matrix();
    if !super::planar_shadow_bounds::rigid_pose(transform) {
        return;
    }
    let inverse = transform.inverse();
    let projection = camera.clip_from_view();
    out.owner = Some((entity, capture.0.revision, transform, projection));
    let preferred = requests.owner == Some((entity, capture.0.revision));
    let candidates = if preferred {
        requests.entities.as_slice()
    } else {
        visible.get(TypeId::of::<Mesh3d>())
    };
    for &mesh in candidates {
        // Reserve time to verify this frame's actual bins after queue sweep.
        if started.elapsed() >= limit / 2 {
            break;
        }
        if out.ranges.contains_key(&mesh) {
            continue;
        }
        if let Ok((bounds, pose)) = meshes.get(mesh) {
            out.ranges.insert(
                mesh,
                depth_range(projection, inverse, pose.to_matrix(), bounds),
            );
        }
    }
    out.remaining = limit.saturating_sub(started.elapsed());
}

#[derive(SystemParam)]
pub(super) struct DonorPhases<'w> {
    donors: Res<'w, Donors>,
    requests: ResMut<'w, DonorRequests>,
    opaque: Res<'w, ViewBinnedRenderPhases<Opaque3d>>,
    mask: Res<'w, ViewBinnedRenderPhases<AlphaMask3d>>,
    deferred: Res<'w, ViewBinnedRenderPhases<Opaque3dDeferred>>,
    masked_deferred: Res<'w, ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
}

impl DonorPhases<'_> {
    pub(super) fn coverage(
        &mut self,
        view: RetainedViewEntity,
        revision: u64,
        pose: Mat4,
        projection: Mat4,
        deferred: bool,
    ) -> Coverage {
        if self.donors.owner != Some((view.main_entity.id(), revision, pose, projection)) {
            return Coverage::Unknown;
        }
        self.requests.owner = Some((view.main_entity.id(), revision));
        self.requests.entities.clear();
        let started = Instant::now();
        let mut coverage = Coverage::Empty;
        let mut add = |entity: bevy_render::sync_world::MainEntity| {
            if started.elapsed() >= self.donors.remaining {
                return false;
            }
            self.requests.entities.push(entity.id());
            coverage = coverage.union(
                self.donors
                    .ranges
                    .get(&entity.id())
                    .copied()
                    .unwrap_or(Coverage::Unknown),
            );
            true
        };
        if !complete(self.opaque.get(&view), &mut add)
            || !complete(self.mask.get(&view), &mut add)
            || (deferred
                && (!complete(self.deferred.get(&view), &mut add)
                    || !complete(self.masked_deferred.get(&view), &mut add)))
        {
            return Coverage::Unknown;
        }
        coverage
    }
}

fn complete<I: BinnedPhaseItem>(
    phase: Option<&BinnedRenderPhase<I>>,
    add: impl FnMut(bevy_render::sync_world::MainEntity) -> bool,
) -> bool {
    phase.is_some_and(|p| {
        p.non_mesh_items.is_empty() && (p.is_empty() || p.mesh_entities().all(add))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_math::{Quat, Vec3, Vec4};

    #[test]
    fn a_missing_phase_or_unknown_member_prevents_empty_coverage() {
        use bevy_render::batching::gpu_preprocessing::GpuPreprocessingMode;
        let owner = RetainedViewEntity::new(Entity::PLACEHOLDER.into(), None, 0);
        let mut phases = ViewBinnedRenderPhases::<Opaque3d>::default();
        assert!(!complete(phases.get(&owner), |_| panic!()));
        phases.prepare_for_new_frame(owner, GpuPreprocessingMode::PreprocessingOnly);
        assert!(complete(phases.get(&owner), |_| panic!()));
        let known = Coverage::Depth { near: 5., far: 9. };
        assert_eq!(Coverage::Empty.union(known), known);
        assert_eq!(Coverage::Unknown.union(known), Coverage::Unknown);
        assert_eq!(
            known.union(Coverage::Unknown).clip(30., 40.),
            Some((30., 40.))
        );
    }

    fn lens() -> Mat4 {
        // Infinite reverse-Z perspective with the near clip replaced by y >= 1.
        Mat4::from_cols(
            Vec4::X,
            Vec4::new(0., 1., -1., 0.),
            Vec4::new(0., 0., -1., -1.),
            Vec4::new(0., 0., 1., 0.),
        )
    }
    #[test]
    fn only_a_box_wholly_outside_a_clip_halfspace_is_empty() {
        let box_ = Aabb::from_min_max(-Vec3::ONE, Vec3::ONE);
        let range = |pos| depth_range(lens(), Mat4::IDENTITY, Mat4::from_translation(pos), &box_);
        assert_eq!(range(Vec3::new(0., -0.1, -10.)), Coverage::Empty);
        assert_eq!(range(Vec3::new(30., 2., -10.)), Coverage::Empty);
        let tangent = range(Vec3::new(0., 0., -10.));
        assert!(tangent.clip(0., 5.).is_none());
        assert!(tangent.clip(9., 11.).is_some());
        assert!(Coverage::Unknown.clip(500., 600.).is_some());
    }
    #[test]
    fn translated_nonuniform_donor_keeps_all_corner_depths_with_margin() {
        let box_ = Aabb::from_min_max(-Vec3::ONE, Vec3::ONE);
        let eye = Vec3::new(98000., 250., -66000.);
        let view = Mat4::from_translation(-eye);
        let model = Mat4::from_scale_rotation_translation(
            Vec3::new(2., 3., 4.),
            Quat::from_rotation_y(0.8),
            eye + Vec3::new(0., 6., -20.),
        );
        let Coverage::Depth { near, far } = depth_range(lens(), view, model, &box_) else {
            panic!()
        };
        for x in [-1., 1.] {
            for y in [-1., 1.] {
                for z in [-1., 1.] {
                    let depth = -(view * model).transform_point3(Vec3::new(x, y, z)).z;
                    assert!(near < depth && depth < far);
                }
            }
        }
        assert!(Coverage::Depth { near, far }.clip(50., 100.).is_none());
    }
}
