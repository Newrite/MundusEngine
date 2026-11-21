//! Measure rigid C3 inputs whose whole authored bounds miss the current receivers.
//! No depth limit toward the sun: an arbitrarily distant up-sun blocker may contribute.
use super::*;
use bevy::{
    camera::{
        primitives::Aabb,
        visibility::{CascadesVisibleEntities, NoAutoAabb},
    },
    ecs::entity::EntityHashSet,
    math::{Affine3A, DVec3},
};

#[derive(Resource, Default)]
pub(in super::super) struct FootprintSample {
    pub(in super::super) view: Option<RetainedViewEntity>,
    pub(in super::super) outside: EntityHashSet,
    pub(in super::super) tested: u32,
    pub(in super::super) cpu: std::time::Duration,
}

pub(super) struct Slabs {
    origin: DVec3,
    planes: Vec<(DVec3, f64, f64)>,
}

impl Slabs {
    pub(super) fn new(g: &Geometry) -> Self {
        let sun = (g.owner.rotation * Vec3::Z).as_dvec3();
        let origin = g.corners[0].as_dvec3();
        // Three Gaussian texels along both light axes, plus normal and depth
        // offsets. The guarded texel is strictly coarser than the actual C3 texel.
        let margin = f64::from(g.texel)
            * (3. + f64::from(g.owner.normal_bias.abs()))
            * std::f64::consts::SQRT_2
            + f64::from(g.owner.depth_bias.abs())
            + f64::from(g.pixel_guard_m);
        // Every edge of the projected convex hull comes from an edge of the
        // original convex polyhedron. The 12 receiver and 3 box edge directions
        // therefore include all separating axes in the plane normal to the sun.
        // Redundant parallel edges are harmless. A degenerate edge is skipped.
        let edges: [(usize, usize); 12] = [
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
            .map(|(a, b)| g.corners[b].as_dvec3() - g.corners[a].as_dvec3())
            .chain([DVec3::X, DVec3::Y, DVec3::Z]);
        let planes = directions
            .filter_map(|edge| sun.cross(edge).try_normalize())
            .map(|normal| {
                let dots = g.corners.map(|p| normal.dot(p.as_dvec3() - origin));
                (
                    normal,
                    dots.into_iter().fold(f64::INFINITY, f64::min) - margin,
                    dots.into_iter().fold(f64::NEG_INFINITY, f64::max) + margin,
                )
            })
            .collect();
        Self { origin, planes }
    }

    pub(super) fn outside(&self, aabb: &Aabb) -> bool {
        let center = aabb.center.as_dvec3();
        let half = aabb.half_extents.as_dvec3();
        let offset = center - self.origin;
        // Roundoff allowance for the renderer's original world-space f32 transforms.
        let pad = 64.
            * f64::from(f32::EPSILON)
            * (center.abs() + self.origin.abs() + half + DVec3::ONE).element_sum();
        self.planes.iter().any(|&(axis, low, high)| {
            let p = axis.dot(offset);
            let radius = axis.abs().dot(half) + pad;
            p + radius < low || p - radius > high
        })
    }
}

pub(super) fn sample(
    route: Extract<Res<crate::route::TerrainFlightRoute>>,
    current: Res<Extracted>,
    lights: Extract<Query<&CascadesVisibleEntities>>,
    rigid: Extract<
        Query<
            (&Aabb, &GlobalTransform),
            (
                With<StaticMeshInstances>,
                With<MeshMaterial3d<StandardMaterial>>,
                With<NoAutoAabb>,
            ),
        >,
    >,
    mut out: ResMut<FootprintSample>,
) {
    let started = std::time::Instant::now();
    out.view = None;
    out.tested = 0;
    out.outside.clear();
    let row = route.recorded_rows();
    if row == 0
        || !(row.is_multiple_of(super::super::shadows::CADENCE)
            || route.first_return_row() == Some(row))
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
    // Missing/oversized samples have no published view, so consumers censor them.
    if groups.entities.len() > 65_536 {
        return;
    }
    let slabs = Slabs::new(g);
    for &entity in &groups.entities {
        if let Ok((aabb, transform)) = rigid.get(entity)
            && transform.affine() == Affine3A::IDENTITY
        {
            out.tested += 1;
            if slabs.outside(aabb) {
                out.outside.insert(entity);
            }
        }
    }
    out.cpu = started.elapsed();
    out.view = Some(id);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unlimited_sun_depth_and_partial_contact_are_retained() {
        let slabs = Slabs {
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
