//! Bounds of the stock directional-shadow lookups for clipped mirror surfaces.
use bevy_math::{DVec2, DVec3, Mat4, UVec2, UVec4, Vec4};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Footprint {
    Full,
    ClearOnly,
    Scissor(UVec4),
}

pub(crate) struct ReceiverSlice {
    pub projection: Mat4,
    pub world_from_view: Mat4,
    pub clip_from_world: Mat4,
    pub viewport: UVec2,
    pub shadow_size: u32,
    pub near: f32,
    pub far: f32,
    /// Largest possible displacement of the shader's biased world position.
    pub bias_distance: f32,
}

pub(super) fn rigid_pose(pose: Mat4) -> bool {
    let axes = [
        pose.x_axis.truncate(),
        pose.y_axis.truncate(),
        pose.z_axis.truncate(),
    ];
    pose.is_finite()
        && pose.row(3) == Vec4::W
        && axes
            .iter()
            .all(|axis| (axis.length_squared() - 1.).abs() <= 1e-4)
        && axes[0].dot(axes[1]).abs() <= 1e-4
        && axes[1].dot(axes[2]).abs() <= 1e-4
        && axes[2].dot(axes[0]).abs() <= 1e-4
}

impl ReceiverSlice {
    pub fn footprint(&self) -> Footprint {
        let p = self.projection;
        let light = self.clip_from_world;
        let pose = self.world_from_view;
        if !p.is_finite()
            || !light.is_finite()
            || !rigid_pose(pose)
            || !self.near.is_finite()
            || !self.far.is_finite()
            || !self.bias_distance.is_finite()
            || self.bias_distance < 0.
            || self.near < 0.
            || self.far <= self.near
            || self.shadow_size == 0
            || self.viewport.min_element() == 0
            || p.row(0) != Vec4::X * p.x_axis.x
            || p.row(1) != Vec4::Y * p.y_axis.y
            || p.row(3) != -Vec4::Z
            || p.x_axis.x <= 0.
            || p.y_axis.y <= 0.
            || light.row(3) != Vec4::W
        {
            return Footprint::Full;
        }
        let plane = p.row(3).as_dvec4() - p.row(2).as_dvec4();
        let length = plane.truncate().length();
        if !length.is_finite() || length < 1e-8 {
            return Footprint::Full;
        }
        let plane = plane / length;
        let slope = DVec2::new(1. / p.x_axis.x as f64, 1. / p.y_axis.y as f64)
            * (DVec2::ONE + 2. / self.viewport.as_dvec2());
        let far = f64::from(self.far);
        let extent = far * (1. + slope.max_element());
        let guard = (64. * f64::from(f32::EPSILON))
            * (1. + extent + pose.w_axis.truncate().abs().max_element() as f64 + plane.w.abs());
        let depths = [(f64::from(self.near) - guard).max(0.), far + guard];
        let corners: [DVec3; 8] = core::array::from_fn(|i| {
            let depth = depths[i >> 2];
            DVec3::new(
                if i & 1 == 0 { -slope.x } else { slope.x },
                if i & 2 == 0 { -slope.y } else { slope.y },
                -1.,
            ) * depth
        });
        let distances = corners.map(|point| plane.dot(point.extend(1.)) + guard);
        let transform = light.as_dmat4() * pose.as_dmat4();
        let mut minimum = DVec2::splat(f64::INFINITY);
        let mut maximum = DVec2::splat(f64::NEG_INFINITY);
        let mut include = |point: DVec3| {
            let ndc = transform * point.extend(1.);
            let pixel = (DVec2::new(ndc.x, -ndc.y) + DVec2::ONE) * (0.5 * self.shadow_size as f64);
            minimum = minimum.min(pixel);
            maximum = maximum.max(pixel);
        };
        for (i, point) in corners.iter().copied().enumerate() {
            if distances[i] >= 0. {
                include(point);
            }
            // Every edge of the clipped convex frustum contributes at most one vertex.
            for axis in [1, 2, 4] {
                let j = i ^ axis;
                if j <= i || (distances[i] < 0.) == (distances[j] < 0.) {
                    continue;
                }
                include(point.lerp(corners[j], distances[i] / (distances[i] - distances[j])));
            }
        }
        if minimum.x == f64::INFINITY {
            return Footprint::ClearOnly;
        }
        // The Gaussian and hardware PCF kernels have radius below four texels.
        // The bias acts in world space before the actual orthographic projection.
        let radius = f64::from(self.bias_distance) + guard;
        let units = DVec2::new(
            light.row(0).truncate().as_dvec3().length(),
            light.row(1).truncate().as_dvec3().length(),
        );
        let padding = units * (radius * 0.5 * self.shadow_size as f64) + DVec2::splat(4.);
        let size = DVec2::splat(self.shadow_size as f64);
        let a = (minimum - padding)
            .floor()
            .clamp(DVec2::ZERO, size)
            .as_uvec2();
        let b = (maximum + padding)
            .ceil()
            .clamp(DVec2::ZERO, size)
            .as_uvec2();
        if a.x >= b.x || a.y >= b.y {
            return Footprint::ClearOnly;
        }
        if a == UVec2::ZERO && b == UVec2::splat(self.shadow_size) {
            return Footprint::Full;
        }
        Footprint::Scissor(UVec4::new(a.x, a.y, b.x - a.x, b.y - a.y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_math::Vec3;

    fn slice() -> ReceiverSlice {
        // Near plane w-z >= 0 iff y >= 2. Other clip faces are perspective.
        let projection = Mat4::from_cols(
            Vec4::X,
            Vec4::new(0., 1., -1., 0.),
            Vec4::new(0., 0., -1., -1.),
            Vec4::new(0., 0., 2., 0.),
        );
        ReceiverSlice {
            projection,
            world_from_view: Mat4::IDENTITY,
            clip_from_world: Mat4::from_scale(Vec3::splat(0.08)),
            viewport: UVec2::splat(128),
            shadow_size: 256,
            near: 0.,
            far: 8.,
            bias_distance: 0.1,
        }
    }
    #[test]
    fn every_visible_surface_bias_and_filter_tap_is_inside_the_scissor() {
        let s = slice();
        let Footprint::Scissor(rect) = s.footprint() else {
            panic!("expected partial cascade")
        };
        assert!(rect.y + rect.w < 128);
        for k in 1..=32 {
            let depth = k as f32 / 4.;
            for i in -8..=8 {
                for j in -8..=8 {
                    let point = Vec3::new(i as f32 * depth / 8., j as f32 * depth / 8., -depth);
                    if point.y < 2. {
                        continue;
                    }
                    for bias in [Vec3::X, -Vec3::X, Vec3::Y, -Vec3::Y] {
                        let pixel = s
                            .clip_from_world
                            .transform_point3(point + bias * s.bias_distance);
                        let x = (1. + pixel.x) * 128.;
                        let y = (1. - pixel.y) * 128.;
                        assert!(x - 3. >= rect.x as f32 && x + 3. < (rect.x + rect.z) as f32);
                        assert!(y - 3. >= rect.y as f32 && y + 3. < (rect.y + rect.w) as f32);
                    }
                }
            }
        }
    }

    #[test]
    fn below_plane_slice_is_empty_and_an_unknown_projection_falls_back_to_stock() {
        let mut s = slice();
        s.far = 1.;
        assert_eq!(s.footprint(), Footprint::ClearOnly);
        s.projection.x_axis.w = 0.1;
        assert_eq!(s.footprint(), Footprint::Full);
    }

    #[test]
    fn narrowing_the_cascade_interval_stays_inside_the_raw_rectangle() {
        let mut slice = slice();
        let Footprint::Scissor(raw) = slice.footprint() else {
            panic!("expected raw scissor");
        };
        slice.near = 3.;
        slice.far = 6.;
        let Footprint::Scissor(narrow) = slice.footprint() else {
            panic!("expected narrowed scissor");
        };
        assert!(raw.x <= narrow.x && narrow.x + narrow.z <= raw.x + raw.z);
        assert!(raw.y <= narrow.y && narrow.y + narrow.w <= raw.y + raw.w);
    }

    #[test]
    fn tilted_clip_and_rotated_world_cascade_keep_their_sampled_texels() {
        use bevy_math::Quat;
        let mut s = slice();
        let origin = Vec3::new(1550., -63., -2050.);
        s.world_from_view = Mat4::from_rotation_translation(Quat::from_rotation_y(0.72), origin);
        s.clip_from_world = Mat4::from_scale(Vec3::splat(0.055))
            * Mat4::from_rotation_x(0.63)
            * Mat4::from_rotation_y(-0.24)
            * Mat4::from_translation(-origin);
        let plane = Vec4::new(0.45, 0.85, -0.15, -2.5);
        let mut rows = s.projection.transpose();
        rows.z_axis = rows.w_axis - plane;
        s.projection = rows.transpose();
        s.near = 3.;
        s.far = 12.;
        let Footprint::Scissor(rect) = s.footprint() else {
            panic!("expected partial map")
        };
        let mut samples = 0;
        for depth in 3..=12 {
            for i in -10..=10 {
                for j in -10..=10 {
                    let view = Vec3::new(i as f32 * 0.1, j as f32 * 0.1, -1.) * depth as f32;
                    if plane.dot(view.extend(1.)) < 0. {
                        continue;
                    }
                    let world = s.world_from_view.transform_point3(view);
                    let ndc = s.clip_from_world.transform_point3(world);
                    if ndc.x.abs() > 1. || ndc.y.abs() > 1. {
                        continue;
                    }
                    let x = (ndc.x + 1.) * 128.;
                    let y = (1. - ndc.y) * 128.;
                    for (pixel, start, length) in [(x, rect.x, rect.z), (y, rect.y, rect.w)] {
                        let lo = (pixel - 3.).floor().max(0.) as u32;
                        let hi = (pixel + 3.).floor().min(255.) as u32;
                        assert!(
                            lo >= start && hi < start + length,
                            "{pixel} outside {rect:?} for {view:?}"
                        );
                    }
                    samples += 1;
                }
            }
        }
        assert!(samples > 1000);
    }
}
