use bevy::math::{Vec2, Vec3, Vec4};
pub(super) fn owner_apart(
    min: Vec2,
    max: Vec2,
    o: Vec2,
    axis: Vec2,
    extent: Vec2,
    pad: f32,
) -> bool {
    let a = axis * extent.x;
    let b = axis.perp() * extent.y;
    if !axis.is_finite()
        || axis == Vec2::ZERO
        || !o.is_finite()
        || !a.is_finite()
        || !b.is_finite()
        || extent.x <= 0.
        || extent.y <= 0.
    {
        return false;
    }
    apart(
        min,
        max,
        o + a.min(Vec2::ZERO) + b.min(Vec2::ZERO),
        o + a.max(Vec2::ZERO) + b.max(Vec2::ZERO),
        pad,
    )
}

pub(super) fn apart(min: Vec2, max: Vec2, lo: Vec2, hi: Vec2, pad: f32) -> bool {
    if !lo.is_finite() || !hi.is_finite() || !pad.is_finite() {
        return false;
    }
    // Cover f32 transforms / unpack rounding; touching is always unknown.
    let magnitude = lo
        .abs()
        .max(hi.abs())
        .max(min.abs())
        .max(max.abs())
        .max_element();
    let margin = pad + 64. * f32::EPSILON * (1. + magnitude + pad);
    (max.cmplt(lo - margin) | min.cmpgt(hi + margin)).any()
}

pub(super) fn body_radius(
    shape: Vec4,
    form: Vec4,
    motion: Vec4,
    strength: f32,
    flutter: f32,
) -> Option<f32> {
    // The plain blade has unit-height tip chord. The initial control polygon
    // is at most 3h, hence the first scale in blade_curve is in [0.6,1].
    // Both resulting controls are <=h, and the tip chord is >=0.6h
    // (all vertical components point up). The second scale is <=5/3;
    // the second tip is s*tip + s*(1-s)*control, within 25h/9.
    // All rows are convex combinations of the final controls, for any bend.
    if !form.is_finite()
        || !motion.is_finite()
        || form.y != 0.
        || form.z != 0.
        || form.w != 0.
        || !shape.is_finite()
        || shape.y < 0.01
        || shape.z < 0.
        || !strength.is_finite()
        || !flutter.is_finite()
    {
        return None;
    }
    let h = shape.y;
    let radius = 3. * h + 2. * shape.z + 0.012 * h * (strength * flutter * (1. - motion.z)).abs();
    radius.is_finite().then_some(radius)
}

pub(super) fn pixel_width(
    origin: Vec4,
    heights: f32,
    min_width_px: f32,
    projection_x: f32,
    viewport_width: u32,
    row: Vec4,
) -> Option<f32> {
    if !origin.is_finite()
        || origin.w <= 0.
        || !heights.is_finite()
        || heights <= 0.
        || !min_width_px.is_finite()
        || min_width_px < 0.
        || !projection_x.is_finite()
        || projection_x <= 0.
        || viewport_width == 0
    {
        return None;
    }
    let abs = row.truncate().abs();
    // Bound clip.w everywhere in the decoded 3D root box. Taking absolute
    // values before the dot also covers cancellation in world coordinates.
    let extent = Vec3::new(origin.w, heights, origin.w);
    let w = abs.dot(origin.truncate().abs() + extent) + row.w.abs();
    let pixel = w * (2. / (projection_x * viewport_width as f32)) * min_width_px;
    // Full diameter allows for the shader's half-width and numeric rounding.
    pixel.is_finite().then_some(pixel)
}
#[cfg(test)]
mod tests {
    use super::*;
    use bevy::math::Vec4;

    #[test]
    fn archived_overview_and_dense_fine_have_opposite_owner_results() {
        // Union flight, gen 435, page [11,67]. The nearest grass-bearing
        // fine attachment anywhere in the archive was [12,79] (704 m).
        let lo = Vec2::new(704., 4288.);
        let hi = lo + 64.;
        let nearest = Vec2::new(768., 5056.);
        assert!(owner_apart(lo, hi, nearest, Vec2::X, Vec2::splat(64.), 4.));
        // Representative packing window around the actual accepted eye;
        // the archive lacks the prepared per-view uniform, so this is a control.
        let eye = Vec2::new(1398.1947, 5152.);
        assert!(apart(lo, hi, eye - 128., eye + 128., 4.));
        let dense = 64. * Vec2::new(106., 80.);
        assert!(!owner_apart(
            dense,
            dense + 64.,
            dense,
            Vec2::X,
            Vec2::splat(64.),
            4.
        ));
    }

    #[test]
    fn rotated_neighbor_spill_and_a_second_packed_view_prevent_clearance() {
        let lo = Vec2::new(704., 4288.);
        let hi = lo + 64.;
        let origin = Vec2::new(766., 4286.);
        // A rotated field ends at z=4286; 2 m of reach touches the domain.
        assert!(owner_apart(
            lo,
            hi,
            origin,
            Vec2::NEG_Y,
            Vec2::splat(16.),
            1.
        ));
        assert!(!owner_apart(
            lo,
            hi,
            origin,
            Vec2::NEG_Y,
            Vec2::splat(16.),
            2.
        ));
        assert!(!apart(lo, hi, lo - 64., hi + 64., 1.));
    }

    #[test]
    fn plain_curve_never_leaves_the_physical_body_bound() {
        use crate::mirror::blade_curve;
        for h in [0.01, 0.3, 0.748, 2.0] {
            let limit =
                body_radius(Vec4::new(h, h, 0., 1.), Vec4::ZERO, Vec4::ZERO, 0., 0.).unwrap();
            for bend_x in -18..=18 {
                for bend_z in -18..=18 {
                    let bend = Vec2::new(bend_x as f32, bend_z as f32) / 16.;
                    for p in blade_curve(h, 0.15, bend, 0.) {
                        assert!(p.is_finite() && p.length() <= limit);
                    }
                }
            }
        }
    }

    #[test]
    fn width_bounds_every_packed_root_and_rejects_unsupported_inputs() {
        let origin = Vec4::new(1398., 275., 5152., 128.);
        let row = Vec4::new(0.5, -0.2, 0.8, -2000.);
        let width = pixel_width(origin, 256., 2., 1.4, 3440, row).unwrap();
        for x in [-128., 128.] {
            for y in [-256., 256.] {
                for z in [-128., 128.] {
                    let p = origin.truncate() + Vec3::new(x, y, z);
                    let shader = row.dot(p.extend(1.)) * 2. / (1.4 * 3440.) * 2.;
                    assert!(width >= shader);
                }
            }
        }
        assert!(pixel_width(origin, 256., 2., 1., 0, row).is_none());
        assert!(pixel_width(origin, 256., 2., 1., 3440, Vec4::NAN).is_none());
        let shape = Vec4::new(0.3, 0.7, 0.04, 30.);
        let still = body_radius(shape, Vec4::ZERO, Vec4::ZERO, 0., 1.).unwrap();
        let wind = body_radius(shape, Vec4::ZERO, Vec4::ZERO, 4., 3.).unwrap();
        assert!(wind > still);
        assert!(body_radius(shape, Vec4::W, Vec4::ZERO, 1., 1.).is_none());
        assert!(body_radius(shape, Vec4::ZERO, Vec4::ZERO, f32::NAN, 1.).is_none());
    }
}
