//! Scheduling only. A high priority cannot authorize a depth test or a skipped draw.
use super::raster::Projection;
use bevy::math::{Vec2, Vec3};

pub(super) const PROBES: usize = 128;

pub(super) fn project(p: Projection, point: Vec3) -> Option<(Vec2, f32)> {
    let c = p.matrix * point.extend(1.);
    (c.is_finite() && c.w > 0.01 && c.z > 0. && c.z < c.w)
        .then(|| (c.truncate().truncate() / c.w, c.w))
}

pub(super) fn score(
    p: Projection,
    [min, max]: [Vec3; 2],
    indices: usize,
    probes: &[(Vec2, f32)],
) -> u32 {
    let mut lo = Vec2::INFINITY;
    let mut hi = Vec2::NEG_INFINITY;
    let mut near = f32::INFINITY;
    for x in [min.x, max.x] {
        for y in [min.y, max.y] {
            for z in [min.z, max.z] {
                if let Some((xy, w)) = project(p, Vec3::new(x, y, z)) {
                    lo = lo.min(xy);
                    hi = hi.max(xy);
                    near = near.min(w);
                }
            }
        }
    }
    lo = lo.max(Vec2::NEG_ONE);
    hi = hi.min(Vec2::ONE);
    let extent = (hi - lo).max(Vec2::ZERO);
    let count = probes
        .iter()
        .filter(|(xy, w)| *w > near && xy.cmpge(lo).all() && xy.cmple(hi).all())
        .count();
    let value = (count as f32 + 1e-7 * extent.x * extent.y) / indices.max(1) as f32;
    // Positive finite floats have the same ordering as their unsigned bits.
    value.to_bits()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::math::{Mat4, UVec2};

    #[test]
    fn favors_pages_with_groups_behind_them_and_breaks_empty_ties_by_area() {
        let p = Projection {
            matrix: Mat4::IDENTITY,
            size: UVec2::splat(128),
        };
        let left = [Vec3::new(-0.8, -0.3, 0.3), Vec3::new(-0.3, 0.3, 0.6)];
        let right = [Vec3::new(0.1, -0.3, 0.3), Vec3::new(0.9, 0.3, 0.6)];
        let in_front = [(Vec2::new(-0.5, 0.), 0.9)];
        assert!(score(p, right, 30, &in_front) > score(p, left, 30, &in_front));
        let behind = [(Vec2::new(-0.5, 0.), 2.)];
        assert!(score(p, left, 30, &behind) > score(p, right, 30, &behind));
        assert!(score(p, left, 30, &behind) > score(p, left, 60, &behind));
        assert!(project(p, Vec3::new(0., 0., -1.)).is_none());
    }
}
