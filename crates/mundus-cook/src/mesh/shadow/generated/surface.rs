use std::ops::Range;

use glam::DVec3;

const LEAF_TRIANGLES: usize = 8;
const MAX_PATCH_DEPTH: u8 = 10;
const VISITS_PER_TRIANGLE: usize = 1024;
// All calculations are in normalized f64 geometry. Leave outward rounding
// for position normalization, closest-point arithmetic and conversion.
const ROUNDING: f64 = 4e-12;

pub(super) fn working_bytes(triangles: u64) -> Option<u64> {
    // The two directional queries build their target BVHs sequentially.
    triangles.checked_mul((size_of::<Triangle>() + 2 * size_of::<Node>()) as u64)
}

pub(super) fn certify(
    positions: &[DVec3],
    source: &[u32],
    alternate: &[u32],
    tolerance: f64,
    current: &impl Fn() -> bool,
) -> Option<f64> {
    let triangles = (source.len() + alternate.len()) / 3;
    let mut work = Work {
        remaining: triangles.saturating_mul(VISITS_PER_TRIANGLE),
        current,
    };
    let mut error = 0f64;
    for (from, to) in [(source, alternate), (alternate, source)] {
        let target = Tree::new(positions, to, &mut work)?;
        for indices in from.chunks_exact(3) {
            work.step()?;
            if let Some(triangle) = Triangle::new(corners(positions, indices)) {
                error = error.max(patch_error(
                    &target,
                    triangle.points,
                    triangle.normal,
                    tolerance,
                    MAX_PATCH_DEPTH,
                    &mut work,
                )?);
            }
        }
    }
    Some(error)
}

struct Work<'a, F> {
    remaining: usize,
    current: &'a F,
}

impl<F: Fn() -> bool> Work<'_, F> {
    fn step(&mut self) -> Option<()> {
        self.remaining = self.remaining.checked_sub(1)?;
        (self.remaining % 128 != 0 || (self.current)()).then_some(())
    }
}

fn corners(positions: &[DVec3], indices: &[u32]) -> [DVec3; 3] {
    std::array::from_fn(|index| positions[indices[index] as usize])
}

fn patch_error(
    target: &Tree,
    points: [DVec3; 3],
    normal: DVec3,
    tolerance: f64,
    depth: u8,
    work: &mut Work<impl Fn() -> bool>,
) -> Option<f64> {
    work.step()?;
    let [a, b, c] = points;
    let center = (a + b + c) / 3.;
    let witness = target.nearest(center, normal, tolerance, work)?;
    // Squared distance to a convex triangle is convex. One common witness
    // bounds the entire patch using only its corner distances.
    let error = points
        .map(|p| witness.distance_squared(p))
        .into_iter()
        .fold(0., f64::max)
        .sqrt()
        + ROUNDING;
    if error <= tolerance {
        return Some(error);
    }
    if depth == 0 {
        return None;
    }
    let ab = (a + b) * 0.5;
    let bc = (b + c) * 0.5;
    let ca = (c + a) * 0.5;
    let mut error = 0f64;
    for child in [[a, ab, ca], [ab, b, bc], [ca, bc, c], [ab, bc, ca]] {
        error = error.max(patch_error(
            target,
            child,
            normal,
            tolerance,
            depth - 1,
            work,
        )?);
    }
    Some(error)
}

#[derive(Clone, Copy)]
struct Triangle {
    points: [DVec3; 3],
    normal: DVec3,
}

impl Triangle {
    fn new(points: [DVec3; 3]) -> Option<Self> {
        let [a, b, c] = points;
        let normal = (b - a).cross(c - a).try_normalize()?;
        Some(Self { points, normal })
    }

    fn center(self) -> DVec3 {
        (self.points[0] + self.points[1] + self.points[2]) / 3.
    }

    fn distance_squared(self, point: DVec3) -> f64 {
        let [a, b, c] = self.points;
        let edges = [(a, b), (b, c), (c, a)];
        if edges
            .iter()
            .all(|&(u, v)| (v - u).cross(point - u).dot(self.normal) >= 0.)
        {
            let distance = (point - a).dot(self.normal);
            return distance * distance;
        }
        edges
            .into_iter()
            .map(|(u, v)| {
                let edge = v - u;
                let t = ((point - u).dot(edge) / edge.length_squared()).clamp(0., 1.);
                point.distance_squared(u + t * edge)
            })
            .fold(f64::INFINITY, f64::min)
    }
}

struct Tree {
    triangles: Vec<Triangle>,
    nodes: Vec<Node>,
}

struct Node {
    min: DVec3,
    max: DVec3,
    triangles: Range<usize>,
    children: Option<[usize; 2]>,
}

impl Node {
    fn distance_squared(&self, point: DVec3) -> f64 {
        (self.min - point)
            .max(point - self.max)
            .max(DVec3::ZERO)
            .length_squared()
    }
}

impl Tree {
    fn new(
        positions: &[DVec3],
        indices: &[u32],
        work: &mut Work<impl Fn() -> bool>,
    ) -> Option<Self> {
        let mut triangles = Vec::with_capacity(indices.len() / 3);
        for indices in indices.chunks_exact(3) {
            work.step()?;
            triangles.extend(Triangle::new(corners(positions, indices)));
        }
        if triangles.is_empty() {
            return None;
        }
        let mut nodes = Vec::with_capacity(triangles.len().checked_mul(2)?);
        Self::build(&mut triangles, 0, &mut nodes, work)?;
        Some(Self { triangles, nodes })
    }

    fn build(
        triangles: &mut [Triangle],
        start: usize,
        nodes: &mut Vec<Node>,
        work: &mut Work<impl Fn() -> bool>,
    ) -> Option<usize> {
        work.step()?;
        let (mut min, mut max) = (DVec3::splat(f64::INFINITY), DVec3::splat(f64::NEG_INFINITY));
        for triangle in triangles.iter() {
            for point in triangle.points {
                min = min.min(point);
                max = max.max(point);
            }
        }
        let slot = nodes.len();
        nodes.push(Node {
            min,
            max,
            triangles: start..start + triangles.len(),
            children: None,
        });
        if triangles.len() > LEAF_TRIANGLES {
            let extent = (max - min).to_array();
            let axis = (0..3)
                .max_by(|&a, &b| extent[a].total_cmp(&extent[b]))
                .unwrap();
            let split = triangles.len() / 2;
            triangles.select_nth_unstable_by(split, |a, b| {
                a.center()[axis].total_cmp(&b.center()[axis])
            });
            let (left, right) = triangles.split_at_mut(split);
            let left = Self::build(left, start, nodes, work)?;
            let right = Self::build(right, start + split, nodes, work)?;
            nodes[slot].children = Some([left, right]);
        }
        Some(slot)
    }

    fn nearest(
        &self,
        point: DVec3,
        normal: DVec3,
        tolerance: f64,
        work: &mut Work<impl Fn() -> bool>,
    ) -> Option<Triangle> {
        let mut query = Nearest {
            point,
            normal,
            distance_squared: tolerance * tolerance,
            triangle: None,
        };
        self.visit(&mut query, 0, work)?;
        query.triangle
    }

    fn visit(
        &self,
        nearest: &mut Nearest,
        index: usize,
        work: &mut Work<impl Fn() -> bool>,
    ) -> Option<()> {
        work.step()?;
        let node = &self.nodes[index];
        if node.distance_squared(nearest.point) > nearest.distance_squared {
            return Some(());
        }
        if let Some([mut a, mut b]) = node.children {
            if self.nodes[b].distance_squared(nearest.point)
                < self.nodes[a].distance_squared(nearest.point)
            {
                std::mem::swap(&mut a, &mut b);
            }
            self.visit(nearest, a, work)?;
            self.visit(nearest, b, work)?;
        } else {
            for &triangle in &self.triangles[node.triangles.clone()] {
                work.step()?;
                // Keep winding compatible with the source stock culling.
                if triangle.normal.dot(nearest.normal) <= 0. {
                    continue;
                }
                let distance_squared = triangle.distance_squared(nearest.point);
                if distance_squared < nearest.distance_squared {
                    nearest.distance_squared = distance_squared;
                    nearest.triangle = Some(triangle);
                }
            }
        }
        Some(())
    }
}

struct Nearest {
    point: DVec3,
    normal: DVec3,
    distance_squared: f64,
    triangle: Option<Triangle>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_two_way_surface_offset_and_checks_winding() {
        let displaced = 0.003;
        let positions = [
            DVec3::ZERO,
            DVec3::X,
            DVec3::Y,
            DVec3::ZERO + displaced * DVec3::Z,
            DVec3::X + displaced * DVec3::Z,
            DVec3::Y + displaced * DVec3::Z,
        ];
        let source = [0, 1, 2];
        let alternate = [3, 4, 5];
        let error = certify(&positions, &source, &alternate, 0.01, &|| true).unwrap();
        assert!((displaced..displaced + 1e-10).contains(&error));
        assert!(certify(&positions, &source, &alternate, 0.001, &|| true).is_none());
        assert!(certify(&positions, &source, &[3, 5, 4], 0.01, &|| true).is_none());
    }
}
