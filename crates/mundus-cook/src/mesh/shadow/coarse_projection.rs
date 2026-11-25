use glam::{DVec2, DVec3};
use mundus_world::{Bounds, shadow_geometry::CoarseOpaqueShadowPolicy};

type Triangles<'a> = (&'a [[f32; 3]], &'a [u32]);

struct ProbeWork<'a, F> {
    remaining: usize,
    max_pixels: usize,
    current: &'a F,
}

impl<F: Fn() -> bool> ProbeWork<'_, F> {
    fn charge(&mut self, work: usize) -> Option<()> {
        self.remaining = self.remaining.checked_sub(work)?;
        Some(())
    }
}

pub(super) fn qualifies(
    bounds: Bounds,
    source: Triangles<'_>,
    alternate: Triangles<'_>,
    policy: CoarseOpaqueShadowPolicy,
    current: &impl Fn() -> bool,
) -> bool {
    let mut work = ProbeWork {
        remaining: policy.max_probe_work.get(),
        max_pixels: policy.max_probe_pixels.get(),
        current,
    };
    for (azimuth, phase) in [(22.5, DVec2::ZERO), (11.25, DVec2::new(0.31, 0.69))] {
        let evidence = compare_at(
            bounds,
            source,
            alternate,
            f64::from(policy.min_texel_meters),
            azimuth,
            phase,
            &mut work,
        );
        if !evidence.is_some_and(|results| {
            results.iter().all(|result| {
                result.missing <= policy.max_missing_coverage
                    && result.added <= policy.max_added_coverage
                    && result.depth_meters <= policy.max_depth_error_meters
            })
        }) {
            return false;
        }
    }
    true
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Evidence {
    pub missing: f64,
    pub added: f64,
    pub depth_meters: f64,
}

#[cfg(test)]
pub(super) fn compare_independent(
    bounds: Bounds,
    source: (&[[f32; 3]], &[u32]),
    alternate: (&[[f32; 3]], &[u32]),
    texel_meters: f64,
) -> Option<[Evidence; 2]> {
    let mut work = ProbeWork {
        remaining: 2_000_000,
        max_pixels: 16_384,
        current: &|| true,
    };
    compare_at(
        bounds,
        source,
        alternate,
        texel_meters,
        11.25,
        DVec2::new(0.31, 0.69),
        &mut work,
    )
}

fn compare_at(
    bounds: Bounds,
    source: (&[[f32; 3]], &[u32]),
    alternate: (&[[f32; 3]], &[u32]),
    texel_meters: f64,
    azimuth_offset: f64,
    phase: DVec2,
    work: &mut ProbeWork<'_, impl Fn() -> bool>,
) -> Option<[Evidence; 2]> {
    // Eight offsets per axis sample different placements relative to the same C3
    // lattice, including trunks narrower than one texel without snapping a pose.
    let spacing = texel_meters / 8.0;
    let mut evidence = [Evidence::default(); 2];
    for (group, elevations) in [[3.0_f64, 9.0], [32.0_f64, 58.0]].into_iter().enumerate() {
        for elevation in elevations {
            let (sine, cosine) = elevation.to_radians().sin_cos();
            for azimuth_index in 0..8 {
                if !(work.current)() {
                    return None;
                }
                let azimuth = (azimuth_offset + 45.0 * f64::from(azimuth_index)).to_radians();
                let ray = DVec3::new(cosine * azimuth.cos(), sine, cosine * azimuth.sin());
                let mut projection = Projection::new(bounds, ray, spacing, work)?;
                projection.offset += phase;
                projection.raster(source, 0, work)?;
                projection.raster(alternate, 1, work)?;
                let result = projection.evidence()?;
                let worst = &mut evidence[group];
                worst.missing = worst.missing.max(result.missing);
                worst.added = worst.added.max(result.added);
                worst.depth_meters = worst.depth_meters.max(result.depth_meters);
            }
        }
    }
    Some(evidence)
}

struct Projection {
    origin: DVec3,
    axes: [DVec3; 3],
    offset: DVec2,
    spacing: f64,
    width: usize,
    height: usize,
    depth: Vec<[f64; 2]>,
}

impl Projection {
    fn new(
        bounds: Bounds,
        ray: DVec3,
        spacing: f64,
        work: &mut ProbeWork<'_, impl Fn() -> bool>,
    ) -> Option<Self> {
        let x = DVec3::Y.cross(ray).normalize();
        let y = ray.cross(x);
        let min = DVec3::from_array(bounds.min.map(f64::from));
        let max = DVec3::from_array(bounds.max.map(f64::from));
        let origin = (min + max) * 0.5;
        let extent = (max - min) * 0.5;
        let half = DVec2::new(x.abs().dot(extent), y.abs().dot(extent));
        let dimensions = (2.0 * half / spacing).ceil() + DVec2::splat(2.0);
        if !dimensions.is_finite() || dimensions.max_element() >= usize::MAX as f64 {
            return None;
        }
        let width = dimensions.x as usize;
        let height = dimensions.y as usize;
        let pixels = width.checked_mul(height)?;
        if pixels > work.max_pixels {
            return None;
        }
        work.charge(pixels.checked_mul(2)?)?;
        let mut depth = Vec::new();
        depth.try_reserve_exact(pixels).ok()?;
        depth.resize(pixels, [f64::NEG_INFINITY; 2]);
        Some(Self {
            origin,
            axes: [x, y, ray],
            offset: half / spacing + DVec2::ONE,
            spacing,
            width,
            height,
            depth,
        })
    }

    fn raster(
        &mut self,
        (positions, indices): Triangles<'_>,
        slot: usize,
        work: &mut ProbeWork<'_, impl Fn() -> bool>,
    ) -> Option<()> {
        work.charge(positions.len().checked_add(indices.len() / 3)?)?;
        let projected = positions
            .iter()
            .map(|position| {
                let local = DVec3::from_array(position.map(f64::from)) - self.origin;
                let [x, y, z] = self.axes.map(|axis| local.dot(axis));
                DVec3::new(
                    x / self.spacing + self.offset.x,
                    y / self.spacing + self.offset.y,
                    z,
                )
            })
            .collect::<Vec<_>>();
        for indices in indices.chunks_exact(3) {
            let points =
                [indices[0], indices[1], indices[2]].map(|index| projected[index as usize]);
            let [a, b, c] = points.map(DVec3::truncate);
            let edge = |a: DVec2, b: DVec2, p: DVec2| (b - a).perp_dot(p - a);
            let area = edge(a, b, c);
            if area <= 1e-10 {
                continue;
            }
            let min = a.min(b).min(c);
            let max = a.max(b).max(c);
            let columns =
                (min.x.floor() as usize).min(self.width)..(max.x.ceil() as usize).min(self.width);
            let rows =
                (min.y.floor() as usize).min(self.height)..(max.y.ceil() as usize).min(self.height);
            work.charge(rows.len().checked_mul(columns.len())?)?;
            for y in rows {
                for x in columns.clone() {
                    let p = DVec2::new(x as f64 + 0.5, y as f64 + 0.5);
                    let xy = [edge(b, c, p), edge(c, a, p), edge(a, b, p)];
                    if xy.iter().any(|&value| value < 0.0) {
                        continue;
                    }
                    let depth =
                        (xy[0] * points[0].z + xy[1] * points[1].z + xy[2] * points[2].z) / area;
                    let pixel = &mut self.depth[y * self.width + x][slot];
                    *pixel = pixel.max(depth);
                }
            }
        }
        Some(())
    }

    fn evidence(&self) -> Option<Evidence> {
        let mut source_count = 0usize;
        let mut missing = 0usize;
        let mut added = 0usize;
        let mut depth_meters = 0.0_f64;
        for &[source, alternate] in &self.depth {
            match (source.is_finite(), alternate.is_finite()) {
                (true, true) => {
                    source_count += 1;
                    depth_meters = depth_meters.max((source - alternate).abs());
                }
                (true, false) => {
                    source_count += 1;
                    missing += 1;
                }
                (false, true) => added += 1,
                (false, false) => {}
            }
        }
        (source_count > 0).then_some(Evidence {
            missing: missing as f64 / source_count as f64,
            added: added as f64 / source_count as f64,
            depth_meters,
        })
    }
}
