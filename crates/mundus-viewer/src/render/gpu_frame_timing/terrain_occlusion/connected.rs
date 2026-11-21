//! Conservative continuous coverage from an indexed patch. An interior shared edge
//! cancels only between opposite, trusted, front-facing triangles of the same draw.
use super::raster::{Projection, Rect};
use bevy::math::{DVec2, DVec3, UVec2, Vec3};
use std::{collections::HashMap, time::Instant};

pub(super) struct Topology {
    neighbors: Vec<[u32; 3]>,
}
impl Topology {
    pub fn build(indices: &[u32], mut allowed: impl FnMut() -> bool) -> Option<Self> {
        let (faces, _) = indices.as_chunks::<3>();
        let mut adjacent = Vec::with_capacity(faces.len());
        let mut edges = HashMap::<(u32, u32), (usize, usize, bool, usize)>::new();
        for (face, idx) in faces.iter().enumerate() {
            if face % 32 == 0 && !allowed() {
                return None;
            }
            adjacent.push([u32::MAX; 3]);
            for side in 0..3 {
                let (a, b) = (idx[side], idx[(side + 1) % 3]);
                let key = (a.min(b), a.max(b));
                use std::collections::hash_map::Entry;
                match edges.entry(key) {
                    Entry::Vacant(slot) => {
                        slot.insert((face, side, a < b, 1));
                    }
                    Entry::Occupied(mut slot) => {
                        let (first, edge, forward, count) = slot.get_mut();
                        *count += 1;
                        if *count == 2 && *forward != (a < b) {
                            adjacent[*first][*edge] = face as u32;
                            adjacent[face][side] = *first as u32;
                        } else if *count == 3 {
                            let other = adjacent[*first][*edge];
                            if other != u32::MAX {
                                for neighbors in &mut adjacent[other as usize] {
                                    if *neighbors == *first as u32 {
                                        *neighbors = u32::MAX
                                    }
                                }
                                adjacent[*first][*edge] = u32::MAX;
                            }
                        }
                    }
                }
            }
        }
        Some(Self {
            neighbors: adjacent,
        })
    }
}

#[derive(Clone, Copy, Default)]
struct Cell {
    stamp: u64,
    inside: bool,
    boundary: bool,
    lower: f64,
}

#[derive(Default)]
pub(super) struct Grid {
    size: UVec2,
    step: u32,
    pixels: UVec2,
    scratch: Vec<Cell>,
    stamp: u64,
    touched: Vec<usize>,
    screen: Vec<Option<DVec3>>,
    front: Vec<bool>,
    pub depths: [Vec<f64>; 2],
    pub has_depth: [bool; 2],
    clear_from: usize,
}
pub(super) type Coverage = Vec<(usize, f64)>;

impl Grid {
    #[cfg(test)]
    fn begin(&mut self, pixels: UVec2) {
        assert!(self.begin_while(pixels, || true));
    }
    pub fn begin_while(&mut self, pixels: UVec2, mut allowed: impl FnMut() -> bool) -> bool {
        self.step = 8.max(pixels.max_element().div_ceil(512));
        self.size = UVec2::new(pixels.x.div_ceil(self.step), pixels.y.div_ceil(self.step));
        self.pixels = pixels;
        let n = (self.size.x * self.size.y) as usize;
        self.has_depth = [false; 2];
        // Growing and clearing may span frames after a resize or a cut.
        // No draw consumes this grid until both depth planes are current.
        if self.scratch.len() < n {
            if !allowed() {
                return false;
            }
            self.scratch.reserve(n - self.scratch.len());
            for z in &mut self.depths {
                z.reserve(n - z.len());
            }
            while self.scratch.len() < n {
                if !allowed() {
                    return false;
                }
                let end = n.min(self.scratch.len() + 512);
                self.scratch.resize(end, Cell::default());
                for z in &mut self.depths {
                    z.resize(end, 0.);
                }
            }
        }
        while self.clear_from < n {
            if !allowed() {
                return false;
            }
            let end = n.min(self.clear_from + 2048);
            for z in &mut self.depths {
                z[self.clear_from..end].fill(0.);
            }
            self.clear_from = end;
        }
        self.clear_from = 0;
        true
    }
    fn coord(&self, p: DVec2) -> UVec2 {
        (p / f64::from(self.step))
            .as_uvec2()
            .min(self.size - UVec2::ONE)
    }
    fn slots(&self, lo: DVec2, hi: DVec2) -> Option<(UVec2, UVec2)> {
        if hi.cmplt(DVec2::ZERO).any() || lo.cmpgt(self.pixels.as_dvec2()).any() {
            return None;
        }
        Some((
            self.coord(lo.max(DVec2::ZERO)),
            self.coord(hi.max(DVec2::ZERO)),
        ))
    }
    fn touch(&mut self, x: u32, y: u32) -> &mut Cell {
        let i = (y * self.size.x + x) as usize;
        if self.scratch[i].stamp != self.stamp {
            self.scratch[i] = Cell {
                stamp: self.stamp,
                lower: f64::INFINITY,
                ..Default::default()
            };
            self.touched.push(i);
        }
        &mut self.scratch[i]
    }

    // No cell is published until the whole patch has been checked. Old activated
    // pages elsewhere in the frame remain usable if this patch reaches the deadline.
    pub fn certify(
        &mut self,
        projection: Projection,
        positions: &[[f32; 3]],
        indices: &[u32],
        topology: &Topology,
        deadline: Instant,
    ) -> Option<Coverage> {
        self.stamp += 1;
        self.touched.clear();
        self.screen.clear();
        self.front.clear();
        for chunk in positions.chunks(64) {
            if Instant::now() >= deadline {
                return None;
            }
            self.screen
                .extend(chunk.iter().map(|p| projection.point(Vec3::from_array(*p))));
        }
        let (faces, _) = indices.as_chunks::<3>();
        for (i, face) in faces.iter().enumerate() {
            if i % 32 == 0 && Instant::now() >= deadline {
                return None;
            }
            let [Some(a), Some(b), Some(c)] = face.map(|j| self.screen[j as usize]) else {
                self.front.push(false);
                continue;
            };
            let p = [a.truncate(), b.truncate(), c.truncate()];
            let signed = (p[1] - p[0]).perp_dot(p[2] - p[0]);
            // Projection.point bounds each axis error below 1/8 pixel. Allow
            // additional fixed-point raster rounding when trusting the orientation
            // of connected faces. A numerically ambiguous neighbour exposes its edge.
            let margin = 0.5 * ((p[1] - p[0]).length() + (p[2] - p[0]).length()) + 0.25;
            self.front.push(signed > margin);
            if signed <= margin {
                continue;
            }
            let Some((lo, hi)) = self.slots(
                p[0].min(p[1]).min(p[2]) - 1.25,
                p[0].max(p[1]).max(p[2]) + 1.25,
            ) else {
                continue;
            };
            let far = a.z.min(b.z).min(c.z);
            for y in lo.y..=hi.y {
                if (y - lo.y) % 4 == 0
                    && (hi.x - lo.x > 16 || hi.y - lo.y > 16)
                    && Instant::now() >= deadline
                {
                    return None;
                }
                for x in lo.x..=hi.x {
                    let origin = UVec2::new(x, y) * self.step;
                    // A non-diagonal interior point also works on the common square
                    // grid where the cell centre lies exactly on a shared edge.
                    let low = origin.as_dvec2();
                    let probe = low
                        + ((origin + self.step).min(self.pixels).as_dvec2() - low)
                            * DVec2::new(0.375, 0.625);
                    let cell = self.touch(x, y);
                    cell.lower = cell.lower.min(far);
                    cell.inside = cell.inside
                        || (0..3).all(|s| {
                            let edge = p[(s + 1) % 3] - p[s];
                            edge.perp_dot(probe - p[s]) > 1e-8 * edge.length()
                        });
                }
            }
        }
        for (i, face) in faces.iter().enumerate() {
            if i % 32 == 0 && Instant::now() >= deadline {
                return None;
            }
            if !self.front[i] {
                continue;
            }
            for side in 0..3 {
                let other = topology.neighbors[i][side];
                if other != u32::MAX && self.front[other as usize] {
                    continue;
                }
                let a = self.screen[face[side] as usize]?.truncate();
                let b = self.screen[face[(side + 1) % 3] as usize]?.truncate();
                let Some((lo, hi)) = self.slots(a.min(b) - 1.25, a.max(b) + 1.25) else {
                    continue;
                };
                for y in lo.y..=hi.y {
                    if (y - lo.y) % 4 == 0
                        && (hi.x - lo.x > 16 || hi.y - lo.y > 16)
                        && Instant::now() >= deadline
                    {
                        return None;
                    }
                    for x in lo.x..=hi.x {
                        let origin = UVec2::new(x, y) * self.step;
                        if intersects(
                            a,
                            b,
                            origin.as_dvec2() - 1.25,
                            (origin + self.step).min(self.pixels).as_dvec2() + 1.25,
                        ) {
                            self.touch(x, y).boundary = true
                        }
                    }
                }
            }
        }
        // With every exposed edge outside, the oriented chain's winding number is
        // constant throughout the guarded cell. A positive interior sample proves
        // coverage everywhere, including across shared indexed raster edges.
        let mut coverage = Vec::new();
        for chunk in self.touched.chunks(128) {
            if Instant::now() >= deadline {
                return None;
            }
            coverage.extend(chunk.iter().copied().filter_map(|slot| {
                let c = self.scratch[slot];
                (c.inside && !c.boundary && c.lower.is_finite()).then_some((slot, c.lower))
            }));
        }
        Some(coverage)
    }
    pub fn activate(
        &mut self,
        family: usize,
        coverage: &Coverage,
        mut allowed: impl FnMut() -> bool,
    ) -> bool {
        for chunk in coverage.chunks(128) {
            if !allowed() {
                return false;
            }
            for &(slot, depth) in chunk {
                self.depths[family][slot] = self.depths[family][slot].max(depth);
            }
            self.has_depth[family] = true;
        }
        true
    }
    pub fn hidden(
        &self,
        family: usize,
        rect: Rect,
        near: f64,
        mut allowed: impl FnMut() -> bool,
    ) -> bool {
        if !self.has_depth[family] {
            return false;
        }
        let (lo, hi) = (self.coord(rect.low), self.coord(rect.high));
        let depth = near + 2e-7;
        let z = &self.depths[family];
        let middle = (lo + hi) / 2;
        if z[(middle.y * self.size.x + middle.x) as usize] <= depth {
            return false;
        }
        (lo.y..=hi.y).all(|y| {
            if (y - lo.y + 1).is_multiple_of(8) && !allowed() {
                return false;
            }
            z[(y * self.size.x + lo.x) as usize..=(y * self.size.x + hi.x) as usize]
                .iter()
                .all(|v| *v > depth)
        })
    }
}
fn intersects(a: DVec2, b: DVec2, lo: DVec2, hi: DVec2) -> bool {
    let (mut t0, mut t1) = (0f64, 1f64);
    for j in 0..2 {
        let d = b[j] - a[j];
        if d.abs() < 1e-12 {
            if a[j] < lo[j] || a[j] > hi[j] {
                return false;
            }
        } else {
            let (u, v) = ((lo[j] - a[j]) / d, (hi[j] - a[j]) / d);
            t0 = t0.max(u.min(v));
            t1 = t1.min(u.max(v));
            if t0 > t1 {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::math::Mat4;
    use std::time::Duration;

    fn mesh() -> [[f32; 3]; 4] {
        [
            [-0.75, -0.75, 0.006],
            [0.75, -0.75, 0.006],
            [0.75, 0.75, 0.006],
            [-0.75, 0.75, 0.006],
        ]
    }
    fn view() -> Projection {
        Projection {
            matrix: Mat4::IDENTITY,
            size: UVec2::splat(64),
        }
    }
    fn center() -> Rect {
        Rect {
            low: DVec2::splat(26.),
            high: DVec2::splat(37.),
        }
    }
    #[test]
    fn connected_terrain_activates_only_the_current_draw_family_and_survives_budget_exhaustion() {
        let p = view();
        let mut g = Grid::default();
        g.begin(p.size);
        let indices = [0, 1, 2, 0, 2, 3];
        let top = Topology::build(&indices, || true).unwrap();
        let cov = g
            .certify(
                p,
                &mesh(),
                &indices,
                &top,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        assert!(!g.hidden(0, center(), 0.003, || true));
        g.activate(1, &cov, || true);
        assert!(g.hidden(1, center(), 0.003, || true));
        assert!(!g.hidden(0, center(), 0.003, || true));
        assert!(
            g.certify(p, &mesh(), &indices, &top, Instant::now())
                .is_none()
        );
        assert!(g.hidden(1, center(), 0.003, || true));
        assert!(!g.hidden(1, center(), 0.006, || true));
        g.activate(0, &cov, || true);
        assert!(g.hidden(0, center(), 0.003, || true));
        g.begin(p.size);
        assert!(!g.hidden(0, center(), 0.003, || true) && !g.hidden(1, center(), 0.003, || true));
    }
    #[test]
    fn interrupted_activation_and_bounds_scan_fail_open() {
        let mut grid = Grid::default();
        grid.begin(UVec2::splat(256));
        let coverage: Coverage = (0..(grid.size.x * grid.size.y) as usize)
            .map(|i| (i, 0.006))
            .collect();
        let mut calls = 0;
        assert!(!grid.activate(0, &coverage, || {
            calls += 1;
            calls == 1
        }));
        let large = Rect {
            low: DVec2::splat(1.),
            high: DVec2::splat(250.),
        };
        assert!(!grid.hidden(0, large, 0.003, || true));
        assert!(grid.activate(0, &coverage, || true));
        assert!(!grid.hidden(0, large, 0.003, || false));
        assert!(grid.hidden(0, large, 0.003, || true));
        assert!(!grid.hidden(1, large, 0.003, || true));
        assert!(Topology::build(&[0, 1, 2], || false).is_none());
    }
    #[test]
    fn missing_backfacing_or_clipped_neighbor_exposes_its_shared_edge() {
        let p = view();
        for (indices, clipped) in [
            (vec![0, 1, 2], false),
            (vec![0, 1, 2, 0, 3, 2], false),
            (vec![0, 1, 2, 0, 2, 3], true),
        ] {
            let mut g = Grid::default();
            g.begin(p.size);
            let mut vertices = mesh();
            if clipped {
                vertices[3][2] = -0.1
            }
            let cov = g
                .certify(
                    p,
                    &vertices,
                    &indices,
                    &Topology::build(&indices, || true).unwrap(),
                    Instant::now() + Duration::from_secs(1),
                )
                .unwrap();
            g.activate(0, &cov, || true);
            assert!(!g.hidden(0, center(), 0.003, || true));
        }
    }
}
