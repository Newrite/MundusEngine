use crate::Bounds;
use glam::DVec3;

pub(super) struct Face {
    axis: usize,
    other: usize,
    edge: f64,
    start: f64,
    step: f64,
    sun: DVec3,
    guard: f64,
    active: bool,
    heights: Vec<f32>,
}

impl Face {
    pub fn new(side: usize, rect: [[f32; 2]; 2], bounds: Bounds, sun: DVec3, bins: usize) -> Self {
        let axis = 2 * side;
        let other = 2 - axis;
        let edge = f64::from(rect[usize::from(sun[axis] > 0.)][side]);
        let start = f64::from(rect[0][1 - side]);
        let width = f64::from(rect[1][1 - side]) - start;
        let magnitude = bounds
            .min
            .into_iter()
            .chain(bounds.max)
            .fold(1f32, |a, b| a.max(b.abs()));
        // Bound the f32 near-ray endpoint and shader bin selection error. Bake
        // uses the exact f32 light vector supplied to the GPU, widened to f64.
        let guard = (64.
            * f64::from(f32::EPSILON)
            * f64::from(magnitude)
            * (1. + sun[other].abs().max(sun.y) / sun[axis].abs()))
        .max(0.05);
        let active = guard.is_finite() && guard < width;
        let initial = if active { bounds.min[1] } else { f32::MAX };
        #[cfg(test)]
        super::bake::attribution::initial_height(side, bins, initial);
        Self {
            axis,
            other,
            edge,
            start,
            step: width / bins as f64,
            sun,
            guard,
            active,
            heights: vec![initial; bins],
        }
    }
    /// Returns (forward distance along the ray, lateral face coordinate, exit height).
    fn project(&self, p: DVec3) -> DVec3 {
        let t = (p[self.axis] - self.edge) / self.sun[self.axis];
        DVec3::new(
            t,
            p[self.other] - self.start - t * self.sun[self.other],
            p.y - t * self.sun.y,
        )
    }
    fn forward(&self) -> f64 {
        -self.guard / self.sun[self.axis].abs()
    }
    pub fn intersects(&self, rect: [[f64; 2]; 2]) -> bool {
        if !self.active {
            return false;
        }
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        let mut furthest = f64::NEG_INFINITY;
        for a in 0..2 {
            for b in 0..2 {
                let q = self.project(DVec3::new(rect[a][0], 0., rect[b][1]));
                lo = lo.min(q.y);
                hi = hi.max(q.y);
                furthest = furthest.max(q.x);
            }
        }
        furthest >= self.forward()
            && hi >= -self.guard
            && lo <= self.step * self.heights.len() as f64 + self.guard
    }
    pub fn polygon(&mut self, points: &[DVec3]) {
        if !self.active {
            return;
        }
        // Input is a triangle or an AABB's horizontal top face. Clip before
        // projection so geometry on the near side cannot raise unrelated bins.
        let mut poly = [DVec3::ZERO; 6];
        let mut n = 0;
        let mut a = self.project(*points.last().unwrap());
        let forward = self.forward();
        for point in points {
            let b = self.project(*point);
            if (a.x >= forward) != (b.x >= forward) {
                poly[n] = a.lerp(b, (forward - a.x) / (b.x - a.x));
                n += 1;
            }
            if b.x >= forward {
                poly[n] = b;
                n += 1;
            }
            a = b;
        }
        let poly = &poly[..n];
        if n == 0 {
            return;
        }
        let lo = poly.iter().map(|p| p.y).fold(f64::INFINITY, f64::min) - self.guard;
        let hi = poly.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max) + self.guard;
        if hi < 0. || lo > self.step * self.heights.len() as f64 {
            return;
        }
        let first = ((lo / self.step).floor() as usize).min(self.heights.len() - 1);
        let last = ((hi / self.step).floor() as usize).min(self.heights.len() - 1);
        for i in first..=last {
            let u0 = i as f64 * self.step - self.guard;
            let u1 = (i + 1) as f64 * self.step + self.guard;
            let mut peak = f64::NEG_INFINITY;
            let mut a = *poly.last().unwrap();
            for &b in poly {
                if (u0..=u1).contains(&b.y) {
                    peak = peak.max(b.z);
                }
                for u in [u0, u1] {
                    if (a.y < u) != (b.y < u) {
                        peak = peak.max(a.z + (b.z - a.z) * ((u - a.y) / (b.y - a.y)));
                    }
                }
                a = b;
            }
            if peak.is_finite() {
                let height = ((peak + self.guard) as f32).next_up();
                #[cfg(test)]
                super::bake::attribution::candidate(self.axis / 2, i, self.heights[i], height);
                self.heights[i] = self.heights[i].max(height);
            }
        }
    }
    pub fn finish(self) -> Vec<f32> {
        self.heights
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raised_external_blocker_between_bin_endpoints_invalidates_the_whole_interval() {
        let sun = DVec3::new(1., 1., 0.).normalize();
        let mut face = Face::new(
            0,
            [[0., 0.], [8., 8.]],
            Bounds {
                min: [-16.; 3],
                max: [32.; 3],
            },
            sun,
            4,
        );
        // Tiny roof at x=12: a ray at y=5 on the x=8 exit meets it at y=9.
        face.polygon(&[
            DVec3::new(12., 10., 2.7),
            DVec3::new(13., 10., 3.),
            DVec3::new(12., 10., 3.2),
        ]);
        let bins = face.finish();
        assert!(bins[1] > 6. && bins[1] < 6.1);
        assert!(bins[0] < 0. && bins[2] < 0.);
    }
}
