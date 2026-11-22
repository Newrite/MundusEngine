//! Receiver bounds for the reversible exterior-eye comparison.

use bevy::math::{DVec4, Mat4};

/// The selected far cascades include the start of the C1-to-C2 blend.
pub(super) fn far_receiver_corners(
    bounds: &[f32],
    overlap: f32,
    clip_from_view: Mat4,
    world_from_view: Mat4,
) -> Option<[[f64; 3]; 8]> {
    let &[a, b, c, d] = bounds else {
        return None;
    };
    if !bounds.iter().all(|value| value.is_finite())
        || !(0. < a && a < b && b < c && c < d)
        || !(0. ..1.).contains(&overlap)
        || !clip_from_view.is_finite()
        || !world_from_view.is_finite()
        || [
            clip_from_view.x_axis.z,
            clip_from_view.y_axis.z,
            clip_from_view.x_axis.w,
            clip_from_view.y_axis.w,
        ] != [0.; 4]
    {
        return None;
    }
    let clip_from_view = clip_from_view.as_dmat4();
    let view_from_clip = clip_from_view.inverse();
    let world_from_clip = world_from_view.as_dmat4() * view_from_clip;
    if !world_from_clip.is_finite() {
        return None;
    }
    let mut corners = [[0.; 3]; 8];
    let distances = [b * (1. - overlap), d];
    for (plane, distance) in corners.chunks_exact_mut(4).zip(distances) {
        let center = clip_from_view * DVec4::new(0., 0., -f64::from(distance), 1.);
        if center.w <= 0. {
            return None;
        }
        let z = center.z / center.w;
        for (corner, (x, y)) in plane
            .iter_mut()
            .zip([(-1., -1.), (-1., 1.), (1., -1.), (1., 1.)])
        {
            let h = world_from_clip * DVec4::new(x, y, z, 1.);
            if !h.is_finite() || h.w <= 0. {
                return None;
            }
            *corner = (h.truncate() / h.w).to_array();
        }
    }
    Some(corners)
}

/// Enclose the current PBR offset and four physical hardware-filter taps.
pub(super) fn receiver_guard(
    corners: &[[f64; 3]; 8],
    texels: [f32; 2],
    normal_bias: f32,
    depth_bias: f32,
) -> Option<f64> {
    if texels
        .iter()
        .any(|value| !value.is_finite() || *value <= 0.)
        || !normal_bias.is_finite()
        || !depth_bias.is_finite()
    {
        return None;
    }
    let world_extent = corners
        .iter()
        .flatten()
        .copied()
        .map(f64::abs)
        .fold(1., f64::max);
    let texel = f64::from(texels[0].max(texels[1]));
    let roundoff = (world_extent + texel) * (64. * f64::from(f32::EPSILON));
    Some(f64::from(depth_bias.abs()) + texel * (2. + f64::from(normal_bias.abs())) + roundoff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{
        camera::{CameraProjection, PerspectiveProjection},
        math::Vec3,
    };

    #[test]
    fn covers_overlap_and_both_far_planes_with_a_shifted_projection() {
        let mut clip = PerspectiveProjection {
            fov: 1.1,
            aspect_ratio: 1.6,
            near: 0.1,
            ..Default::default()
        }
        .get_clip_from_view();
        clip.z_axis.x += 0.01;
        clip.z_axis.y -= 0.005;
        let view = Mat4::from_translation(Vec3::new(345., 25., 9.)) * Mat4::from_rotation_y(0.7);
        let bounds = [45., 120., 250., 840.];
        let corners = far_receiver_corners(&bounds, 0.25, clip, view).unwrap();
        let view_from_world = view.as_dmat4().inverse();
        for (i, point) in corners.iter().enumerate() {
            let point = DVec4::new(point[0], point[1], point[2], 1.);
            let sampled = view_from_world * point;
            assert!((sampled.z + [90., 840.][i / 4]).abs() < 1e-8);
            let projected = clip.as_dmat4() * sampled;
            let xy = projected.truncate() / projected.w;
            assert!((xy.x.abs() - 1.).abs() < 1e-8 && (xy.y.abs() - 1.).abs() < 1e-8);
        }
        assert!(receiver_guard(&corners, [2., 6.], -3., 0.4).unwrap() > 30.4);
        assert!(far_receiver_corners(&bounds[..3], 0.25, clip, view).is_none());
        assert!(far_receiver_corners(&bounds, f32::NAN, clip, view).is_none());
    }
}
