use bevy_app::{App, Plugin};
use bevy_ecs::resource::Resource;
use bevy_math::{Mat4, Vec2};
use bevy_render::{view::PreparedViewRays, RenderApp};

/// Generate the aerial lookup on stable perspective rays. The LUT reuse plugin
/// can then retain it across frames whose camera change is only temporal jitter.
pub struct AtmosphereStableAerialRaysPlugin;

#[derive(Default, Resource)]
pub(super) struct StableAerialRays;

impl Plugin for AtmosphereStableAerialRaysPlugin {
    fn build(&self, app: &mut App) {
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render
                .init_resource::<StableAerialRays>()
                .init_resource::<PreparedViewRays>();
        }
    }
}

pub(super) struct AerialRayMapping {
    pub view_from_clip: Mat4,
    pub uv_shift: Vec2,
}

impl AerialRayMapping {
    pub fn new(stable: Mat4, mut current: Mat4) -> Option<Self> {
        // For Bevy's perspective projection clip.w = -view.z. Jitter changes
        // only the two xy coefficients of view.z in the projection matrix.
        if !stable.is_finite()
            || !current.is_finite()
            || stable.x_axis.w != 0.0
            || stable.y_axis.w != 0.0
            || stable.z_axis.w != -1.0
            || stable.w_axis.w != 0.0
        {
            return None;
        }
        let delta = Vec2::new(
            current.z_axis.x - stable.z_axis.x,
            current.z_axis.y - stable.z_axis.y,
        );
        current.z_axis.x = stable.z_axis.x;
        current.z_axis.y = stable.z_axis.y;
        if current != stable {
            return None;
        }
        let view_from_clip = stable.inverse();
        let uv_shift = delta * Vec2::new(0.5, -0.5);
        (view_from_clip.is_finite() && uv_shift.is_finite()).then_some(Self {
            view_from_clip,
            uv_shift,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_math::{Vec3, Vec4};
    use bevy_render::camera::TemporalJitter;

    fn ray(view_from_clip: Mat4, uv: Vec2) -> Vec3 {
        let ndc = uv * Vec2::new(2.0, -2.0) + Vec2::new(-1.0, 1.0);
        let homogeneous = view_from_clip * Vec4::new(ndc.x, ndc.y, 1.0, 1.0);
        (homogeneous.truncate() / homogeneous.w).normalize()
    }

    #[test]
    fn stable_lookup_maps_the_actual_perspective_fragment_ray() {
        let mut stable = Mat4::perspective_infinite_reverse_rh(0.78, 3440.0 / 1440.0, 0.05);
        stable.z_axis.x = 0.11;
        stable.z_axis.y = -0.15;
        for offset in [Vec2::ZERO, Vec2::new(0.5, -0.3), Vec2::new(-0.4, 0.5)] {
            let mut current = stable;
            TemporalJitter { offset }.jitter_projection(&mut current, Vec2::new(3440., 1440.));
            let mapped = AerialRayMapping::new(stable, current).unwrap();
            assert_eq!(mapped.view_from_clip, stable.inverse());
            assert!(
                mapped
                    .uv_shift
                    .abs_diff_eq(offset / Vec2::new(3440., 1440.), 1e-8)
            );
            for uv in [Vec2::ZERO, Vec2::new(0.21, 0.74), Vec2::ONE] {
                assert!(
                    ray(mapped.view_from_clip, uv + mapped.uv_shift)
                        .abs_diff_eq(ray(current.inverse(), uv), 3e-7)
                );
            }
        }
    }

    #[test]
    fn unsupported_or_changed_projection_falls_back_to_current_rays() {
        let ortho = Mat4::orthographic_rh(-1., 1., -1., 1., 0.1, 10.);
        assert!(AerialRayMapping::new(ortho, ortho).is_none());
        let stable = Mat4::perspective_infinite_reverse_rh(0.78, 2.0, 0.05);
        let mut changed = stable;
        changed.x_axis.x *= 2.0;
        assert!(AerialRayMapping::new(stable, changed).is_none());
        changed = stable;
        changed.z_axis.x = f32::NAN;
        assert!(AerialRayMapping::new(stable, changed).is_none());
    }
}
