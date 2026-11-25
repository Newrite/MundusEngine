use super::ShadowReceiverRegion;
use bevy_camera::primitives::Aabb;
use bevy_math::{DVec3, Mat4, Vec3, Vec4};

/// Padded projection of a camera's receiver split perpendicular to the producer's light ray.
/// The volume is unbounded along that ray, including arbitrarily distant upstream casters.
#[derive(Debug)]
pub struct ProjectedShadowReceivers {
    origin: DVec3,
    planes: Vec<(DVec3, f64, f64)>,
}

impl ProjectedShadowReceivers {
    /// Build the footprint using the equal-UV ray of the actual orthographic shadow projection.
    pub fn from_projection(corners: &[Vec3; 8], clip: Mat4, margin_m: f64) -> Option<Self> {
        if !clip.is_finite() || clip.row(3) != Vec4::W {
            return None;
        }
        let x = clip.row(0).truncate().as_dvec3();
        let y = clip.row(1).truncate().as_dvec3();
        let ray = x.cross(y);
        if ray.length_squared() <= f64::EPSILON * x.length_squared() * y.length_squared() {
            return None;
        }
        Self::new(corners, ray, margin_m)
    }

    /// Corners follow the camera projection's near/far winding, and margin is radial world distance.
    pub fn new(corners: &[Vec3; 8], ray: DVec3, margin_m: f64) -> Option<Self> {
        let ray = ray.try_normalize()?;
        if !corners.iter().all(|p| p.is_finite()) || !margin_m.is_finite() || margin_m < 0. {
            return None;
        }
        let origin = corners[0].as_dvec3();
        let relative = corners.map(|p| p.as_dvec3() - origin);
        // Each edge of the projected receiver hull is a projected polyhedron edge.
        // The three world axes supply the projected edges of the candidate AABB.
        let edges = [
            (0, 1),
            (1, 2),
            (2, 3),
            (3, 0),
            (4, 5),
            (5, 6),
            (6, 7),
            (7, 4),
            (0, 4),
            (1, 5),
            (2, 6),
            (3, 7),
        ];
        let directions = edges
            .into_iter()
            .map(|(a, b)| relative[b] - relative[a])
            .chain([DVec3::X, DVec3::Y, DVec3::Z]);
        let planes = directions
            .filter_map(|edge| {
                let axis = ray.cross(edge);
                // Normalizing an almost parallel edge can magnify roundoff into a
                // spurious depth cutoff for a very distant caster. Dropping the
                // ill-conditioned separating axis conservatively retains casters.
                (axis.length_squared() > f64::EPSILON * edge.length_squared())
                    .then(|| axis.normalize())
            })
            .map(|n| {
                let (lo, hi) =
                    relative
                        .iter()
                        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| {
                            let dot = n.dot(*p);
                            (lo.min(dot), hi.max(dot))
                        });
                (n, lo - margin_m, hi + margin_m)
            })
            .collect();
        Some(Self { origin, planes })
    }

    /// Every current receiver and its complete sampling neighborhood must fit the original
    /// cut. Testing the corners suffices for their convex hull. The stored axes belong to
    /// the producer's projection even when the current sun has since moved.
    pub fn covers_receivers(&self, corners: &[Vec3; 8], sampling_margin_m: f64) -> bool {
        sampling_margin_m.is_finite()
            && sampling_margin_m >= 0.
            && corners.iter().all(|p| {
                let p = p.as_dvec3();
                let r = sampling_margin_m + self.roundoff(p, DVec3::ZERO);
                p.is_finite()
                    && self.planes.iter().all(|&(n, lo, hi)| {
                        let v = n.dot(p - self.origin);
                        lo <= v - r && v + r <= hi
                    })
            })
    }

    fn roundoff(&self, center: DVec3, half: DVec3) -> f64 {
        64. * f64::from(f32::EPSILON)
            * (center.abs() + self.origin.abs() + half + DVec3::ONE).element_sum()
    }

    fn test<const INSIDE: bool>(&self, bounds: &Aabb) -> bool {
        let center = bounds.center.as_dvec3();
        let half = bounds.half_extents.as_dvec3();
        if !center.is_finite() || !half.is_finite() || half.min_element() < 0. {
            return false;
        }
        let offset = center - self.origin;
        let pad = self.roundoff(center, half);
        let separated_or_crossing = self.planes.iter().any(|&(n, lo, hi)| {
            let p = n.dot(offset);
            let r = n.abs().dot(half) + pad;
            if INSIDE {
                p - r < lo || p + r > hi
            } else {
                p + r < lo || p - r > hi
            }
        });
        if INSIDE {
            !separated_or_crossing
        } else {
            separated_or_crossing
        }
    }
}

impl ShadowReceiverRegion for ProjectedShadowReceivers {
    fn outside(&self, bounds: &Aabb) -> bool {
        self.test::<false>(bounds)
    }

    fn contains(&self, bounds: &Aabb) -> bool {
        self.test::<true>(bounds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projected_guard_proves_the_whole_moving_receiver_and_its_filter() {
        let corners = std::array::from_fn(|i| {
            let xy = [Vec3::X, Vec3::Y, Vec3::NEG_X, Vec3::NEG_Y][i % 4] * 10.;
            xy + Vec3::Z * (i / 4 + 1) as f32
        });
        let clip = Mat4::from_scale(Vec3::new(0.05, 0.05, 0.1));
        let region = ProjectedShadowReceivers::from_projection(&corners, clip, 4.).unwrap();
        let moved = corners.map(|p| p + 2. * Vec3::X);
        assert!(region.covers_receivers(&moved, 1.));
        assert!(!region.covers_receivers(&moved, 2.1));
        // The old atlas rectangle covers this corner, but the producer omitted its casters.
        let outside = Vec3::new(9., 9., 2.);
        assert!(clip.transform_point3(outside).abs().max_element() < 1.);
        assert!(!region.covers_receivers(&[outside; 8], 0.5));
        let caster = |p: Vec3| Aabb {
            center: p.into(),
            half_extents: Vec3::splat(0.05).into(),
        };
        assert!(region.outside(&caster(outside)));
        assert!(!region.outside(&caster(moved[0] + Vec3::Z * 100_000.)));
        assert!(!region.covers_receivers(&[Vec3::NAN; 8], 0.));
        assert!(!region.covers_receivers(&corners, f64::NAN));
        assert!(ProjectedShadowReceivers::from_projection(&corners, Mat4::ZERO, 4.).is_none());
    }

    #[test]
    fn held_region_follows_the_equal_uv_ray_of_its_producer() {
        let corners = std::array::from_fn(|i| {
            let xy = [Vec3::X, Vec3::Y, Vec3::NEG_X, Vec3::NEG_Y][i % 4];
            xy + Vec3::Z * (i / 4) as f32
        });
        let rotation = Mat4::from_rotation_y(0.5);
        let producer_ray = rotation.inverse().transform_vector3(Vec3::Z);
        let producer = ProjectedShadowReceivers::from_projection(&corners, rotation, 1.).unwrap();
        let along_old_ray = corners.map(|corner| corner + 100. * producer_ray);
        let along_new_ray = corners.map(|corner| corner + 100. * Vec3::Z);
        assert!(producer.covers_receivers(&along_old_ray, 0.1));
        assert!(!producer.covers_receivers(&along_new_ray, 0.1));
    }

    #[test]
    fn unlimited_sun_depth_and_partial_contact_are_retained() {
        let slabs = ProjectedShadowReceivers {
            origin: DVec3::ZERO,
            planes: [
                DVec3::X,
                DVec3::Y,
                (DVec3::X + DVec3::Y).normalize(),
                (DVec3::X - DVec3::Y).normalize(),
            ]
            .map(|n| (n, -10., 10.))
            .to_vec(),
        };
        let box_at = |x, y, z| Aabb {
            center: Vec3::new(x, y, z).into(),
            half_extents: Vec3::ONE.into(),
        };
        assert!(!slabs.outside(&box_at(0., 0., 100000.)));
        assert!(!slabs.outside(&box_at(10.75, 0., 100.)));
        assert!(slabs.outside(&box_at(9., 9., 100.)));
        assert!(slabs.outside(&box_at(-30., 0., -100.)));
    }
}
