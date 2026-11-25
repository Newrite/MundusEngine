//! Selects which far layers can retain their previous physical depth.

use bevy_app::App;
use bevy_camera::visibility::RenderLayers;
use bevy_ecs::{prelude::*, schedule::ScheduleLabel};
use bevy_light::{ShadowFilteringMethod, cascade::Cascade};
use bevy_math::{Mat4, UVec2, Vec3};
use bevy_platform::time::Instant;
use bevy_render::{
    RenderApp,
    batching::gpu_preprocessing::GpuPreprocessingMode,
    camera::{ExtractedCamera, SortedCameras},
    render_resource::TextureId,
    view::{ExtractedView, RetainedViewEntity},
};
use core::num::NonZeroU32;

use crate::{
    DirectionalCasterContent, DirectionalDepthHistory, DirectionalDepthWrite, PlanarWaterCapture,
    PlanarWaterReceiver,
    render::{directional_shadow_source::linked_planar_views, light::PendingDirectionalView},
};

/// Cadence of the ordinary far directional maps. One requests a new map each
/// frame. A deadline or incompatible content overrides a scheduled hold.
#[derive(Resource, Clone, Copy, Debug)]
pub struct DirectionalCascadeCadence {
    pub c2_interval: NonZeroU32,
    pub c3_interval: NonZeroU32,
    pub max_age_seconds: f32,
    pub max_sun_error_texels: f32,
    /// Bound the extent of ordinary rigid placement changes deferred until refresh.
    pub max_deferred_static_span_texels: f32,
    pub guard_texels: f32,
}

impl DirectionalCascadeCadence {
    pub fn install(self, app: &mut App) {
        if !self.is_valid() {
            return;
        }
        app.insert_resource(self);
        crate::opaque_snapshot::install_cadence_guard(app);
        DirectionalCasterContent::install(app);
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render.insert_resource(self);
            DirectionalDepthHistory::install(render);
        }
    }

    pub fn is_valid(self) -> bool {
        self.max_age_seconds.is_finite()
            && self.max_age_seconds > 0.
            && self.max_sun_error_texels.is_finite()
            && self.max_sun_error_texels > 0.
            && self.max_deferred_static_span_texels.is_finite()
            && self.max_deferred_static_span_texels >= 0.
            && self.guard_texels.is_finite()
            && self.guard_texels > 0.
    }

    fn period(self, cascade: u32) -> u32 {
        match cascade {
            2 => self.c2_interval.get(),
            3 => self.c3_interval.get(),
            _ => 1,
        }
    }
}

/// One actual camera claim on a layer, including claims which cannot hold it.
pub(super) struct Claim {
    pub camera: Entity,
    pub camera_index: usize,
    pub view: Entity,
    pub retained: RetainedViewEntity,
    pub light_index: usize,
    pub layer: u32,
    pub preprocessing: GpuPreprocessingMode,
    pub candidate: Option<Candidate>,
    pub pending_view: Option<PendingDirectionalView>,
}

pub(super) struct Candidate {
    pub receivers: [Vec3; 8],
    pub clip: Mat4,
    pub peer: Option<Entity>,
    pub bias: [f32; 2],
    pub direction: Vec3,
    pub light_layers: RenderLayers,
    pub has_caster_receiver_region: bool,
}

impl Candidate {
    pub fn new(
        cascade: &Cascade,
        guarded: bool,
        bias: [f32; 2],
        direction: Vec3,
        light_layers: &RenderLayers,
    ) -> Option<Self> {
        if !guarded || cascade.receiver_guard_texels <= 0. || !direction.is_normalized() {
            return None;
        }
        Some(Self {
            receivers: cascade.receiver_corners?,
            clip: cascade.clip_from_world,
            peer: cascade.shared_with,
            bias,
            direction,
            light_layers: light_layers.clone(),
            has_caster_receiver_region: cascade.caster_receiver_region.is_some(),
        })
    }
}

type CameraInfo<'a> = (
    &'a ExtractedView,
    &'a ExtractedCamera,
    Option<&'a PlanarWaterReceiver>,
    Option<&'a PlanarWaterCapture>,
    Option<&'a ShadowFilteringMethod>,
);

pub(super) type Cameras<'w, 's> = Query<'w, 's, CameraInfo<'static>>;

pub(super) struct Frame<'a> {
    pub policy: DirectionalCascadeCadence,
    pub history: &'a DirectionalDepthHistory,
    pub content: Option<&'a DirectionalCasterContent>,
    pub texture: TextureId,
    pub queue: Option<u64>,
    pub frame: u32,
}

impl Frame<'_> {
    pub fn retain(
        &self,
        claims: &[Claim],
        cameras: &Cameras,
        sorted: &SortedCameras,
        now: Instant,
    ) -> Result<DirectionalDepthWrite, &'static str> {
        let primary = claims.last().ok_or("unowned_layer")?;
        let cascade = primary.retained.subview_index;
        let period = self.policy.period(cascade);
        if period <= 1 || self.frame % period == u32::from(cascade == 3) {
            return Err("scheduled_update");
        }
        let content = self.content.ok_or("content_unavailable")?;
        let current_revision = content.revision().ok_or("content_unavailable")?;
        let write = self
            .history
            .submitted(
                self.texture,
                primary.layer,
                self.queue.ok_or("queue_unavailable")?,
            )
            .ok_or("depth_unavailable")?;
        if !write.sampling.guarded {
            return Err("unguarded_depth");
        }
        let age = self.frame.wrapping_sub(write.producer.frame);
        if age == 0
            || age >= period
            || now
                .saturating_duration_since(write.recorded_at)
                .as_secs_f32()
                > self.policy.max_age_seconds
        {
            return Err("age_limit");
        }
        if write.producer.retained != primary.retained {
            return Err("different_writer");
        }
        let (primary_view, primary_camera, receiver, capture, _) = cameras
            .get(primary.camera)
            .map_err(|_| "camera_unavailable")?;
        if capture.is_some()
            || primary_camera.schedule != bevy_core_pipeline::schedule::Core3d.intern()
        {
            return Err("camera_ownership");
        }
        let peer = match claims {
            [single] if single.candidate.as_ref().is_some_and(|c| c.peer.is_none()) => None,
            [mirror, primary] => {
                let (mirror_view, mirror_camera, _, capture, _) = cameras
                    .get(mirror.camera)
                    .map_err(|_| "camera_unavailable")?;
                let (Some(receiver), Some(capture), Some(main), Some(reflected)) = (
                    receiver,
                    capture,
                    primary.candidate.as_ref(),
                    mirror.candidate.as_ref(),
                ) else {
                    return Err("unproved_shared_layer");
                };
                let Some(peer) = mirror.retained.auxiliary_entity else {
                    return Err("camera_ownership");
                };
                if mirror.retained.main_entity != primary.retained.main_entity
                    || mirror.retained.subview_index != cascade
                    || main.peer != Some(peer.id())
                    || reflected.peer != primary.retained.auxiliary_entity.map(|entity| entity.id())
                    || main.clip != reflected.clip
                    || mirror_camera.schedule != primary_camera.schedule
                    || !linked_planar_views(
                        (receiver, primary_view, primary_camera),
                        (capture, mirror_view, mirror_camera),
                    )
                    || !sorted
                        .0
                        .windows(2)
                        .any(|p| p[0].entity == mirror.camera && p[1].entity == primary.camera)
                {
                    return Err("unproved_shared_layer");
                }
                Some(peer)
            }
            _ => return Err("competing_layer_writers"),
        };
        if write.shared_with != peer {
            return Err("shared_family_changed");
        }

        let clip = Mat4::from_cols_array(&write.producer.clip_from_world.map(f32::from_bits));
        for claim in claims {
            let candidate = claim.candidate.as_ref().ok_or("coverage_unavailable")?;
            let (view, _, _, _, filtering) = cameras
                .get(claim.camera)
                .map_err(|_| "camera_unavailable")?;
            let filter_texels = match filtering.copied().unwrap_or_default() {
                ShadowFilteringMethod::Hardware2x2 => 1.,
                ShadowFilteringMethod::Gaussian => 3.,
                ShadowFilteringMethod::Temporal => return Err("unsupported_filter"),
            };
            if candidate.bias.map(f32::to_bits)
                != [write.producer.depth_bias, write.producer.normal_bias]
            {
                return Err("bias_changed");
            }
            if candidate.light_layers != write.light_layers {
                return Err("light_layers_changed");
            }
            if write.sampling.caster_receiver_region.is_some()
                && !candidate.has_caster_receiver_region
            {
                return Err("receiver_scope_changed");
            }
            if !covers(
                clip,
                UVec2::new(view.viewport.z, view.viewport.w),
                candidate,
                &write,
                filter_texels,
            ) {
                return Err("receiver_guard");
            }
            let sun_error = sun_motion(
                write.sampling.dir_to_light,
                candidate.direction,
                depth_span(clip),
                write.sampling.texel_size,
            );
            tracing::debug!(target: "bevy_pbr::directional_cadence",
                frame = self.frame, cascade, source_frame = write.producer.frame,
                angle_degrees = sun_error.degrees, estimated_texels = sun_error.texels,
                allowed_texels = self.policy.max_sun_error_texels, "directional sun motion");
            if !(sun_error.texels <= self.policy.max_sun_error_texels) {
                return Err("sun_drift");
            }
        }
        let texel = f64::from(write.sampling.texel_size);
        let max_static_span = (self.policy.max_deferred_static_span_texels > 0.)
            .then(|| f64::from(self.policy.max_deferred_static_span_texels) * texel);
        if !write.content_revision.is_some_and(|revision| {
            revision == current_revision
                || content.valid_since(
                    revision,
                    self.frame,
                    write.spatial_caster_validation.then_some((
                        &write.caster_frustum,
                        write.sampling.caster_receiver_region.as_deref(),
                    )),
                    &write.light_layers,
                    |entity, old, new| write.wrote_opaque_family(entity, old, new),
                    max_static_span,
                )
        }) {
            return Err("caster_change");
        }
        Ok(write)
    }
}

fn depth_span(clip: Mat4) -> f32 {
    Vec3::new(clip.x_axis.z, clip.y_axis.z, clip.z_axis.z).length_recip()
}

fn covers(
    clip: Mat4,
    viewport: UVec2,
    candidate: &Candidate,
    old: &DirectionalDepthWrite,
    filter_texels: f32,
) -> bool {
    if viewport.min_element() == 0 {
        return false;
    }
    let corners = candidate.receivers;
    let pixel = corners[4].distance(corners[7]) / viewport.x as f32
        + corners[4].distance(corners[5]) / viewport.y as f32;
    let texel = old.sampling.texel_size;
    let bias = candidate.bias[0].abs() + candidate.bias[1].abs() * texel;
    if old
        .sampling
        .caster_receiver_region
        .as_ref()
        .is_some_and(|region| {
            let margin =
                (filter_texels + candidate.bias[1].abs()) * texel * core::f32::consts::SQRT_2
                    + candidate.bias[0].abs()
                    + pixel;
            !region.covers_receivers(&corners, f64::from(margin))
        })
    {
        return false;
    }
    let margin_xy =
        2. * (pixel + bias + filter_texels * texel) / (old.producer.size[0] as f32 * texel);
    let margin_z = (pixel + bias) / depth_span(clip);
    corners.iter().all(|&corner| {
        let p = clip.transform_point3(corner);
        p.x.abs() <= 1. - margin_xy
            && p.y.abs() <= 1. - margin_xy
            && p.z >= margin_z
            && p.z <= 1. - margin_z
    })
}

struct SunMotion {
    degrees: f32,
    texels: f32,
}

fn sun_motion(previous: Vec3, direction: Vec3, depth_m: f32, metres_per_texel: f32) -> SunMotion {
    if previous == direction {
        return SunMotion {
            degrees: 0.,
            texels: 0.,
        };
    }
    let sine = previous.cross(direction).length();
    let cosine = previous.dot(direction);
    // The error budget lives in the old shadow map, so use the transverse
    // shift in its light plane. The projection depth supplies a reference
    // length for this estimate. Ground-plane displacement is a different unit.
    let texels = if cosine > 0. && previous.y.signum() == direction.y.signum() {
        sine / cosine * depth_m / metres_per_texel
    } else {
        f32::INFINITY
    };
    SunMotion {
        degrees: sine.atan2(cosine).to_degrees(),
        texels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_plane_motion_uses_angle_and_physical_texel_size() {
        let previous = Vec3::new(1., 0.2, 0.).normalize();
        let direction = bevy_math::Quat::from_rotation_y(0.001) * previous;
        let estimate = sun_motion(previous, direction, 5_000., 2.);
        let expected = estimate.degrees.to_radians().tan() * 2_500.;
        assert!((estimate.texels - expected).abs() < 1e-5);
        assert!(estimate.texels < 3.);
        assert_eq!(sun_motion(previous, previous, 5_000., 2.).texels, 0.);
        let below = Vec3::new(previous.x, -previous.y, previous.z);
        assert!(sun_motion(previous, below, 5_000., 2.).texels.is_infinite());
    }
}
