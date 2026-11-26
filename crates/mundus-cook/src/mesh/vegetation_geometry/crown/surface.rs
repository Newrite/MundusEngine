use glam::DVec3;

use super::{Grid, Position};

pub(super) fn extract(grid: &Grid) -> (Vec<Position>, Vec<u32>) {
    let [width, height, depth] = grid.size.map(|n| n - 1);
    let mut vertex_by_cube = vec![u32::MAX; grid.samples.len()];
    let mut vertices = Vec::new();
    for z in 0..depth {
        for y in 0..height {
            for x in 0..width {
                let occupied = std::array::from_fn::<_, 8, _>(|i| {
                    grid.samples[grid.index([x + (i & 1), y + ((i >> 1) & 1), z + (i >> 2)])]
                        .is_set()
                });
                if occupied.iter().all(|&value| value == occupied[0]) {
                    continue;
                }
                // Surface nets places one vertex per mixed cube. A binary
                // field crosses a cube edge at its midpoint.
                let mut sum = DVec3::ZERO;
                let mut count = 0;
                for (corner, inside) in occupied.into_iter().enumerate() {
                    let p = corner_offset(corner);
                    for axis in 0..3 {
                        let bit = 1 << axis;
                        if corner & bit == 0 && occupied[corner | bit] != inside {
                            let mut midpoint = p;
                            midpoint[axis] += 0.5;
                            sum += midpoint;
                            count += 1;
                        }
                    }
                }
                let center = DVec3::new(x as f64, y as f64, z as f64) + sum / f64::from(count);
                vertex_by_cube[grid.index([x, y, z])] = vertices.len() as u32;
                vertices.push(grid.position(center));
            }
        }
    }
    let mut indices = Vec::new();
    for z in 0..depth {
        for y in 0..height {
            for x in 0..width {
                let p = [x, y, z];
                let inside = grid.samples[grid.index(p)].is_set();
                for axis in 0..3 {
                    let b = (axis + 1) % 3;
                    let c = (axis + 2) % 3;
                    if p[b] == 0 || p[c] == 0 {
                        continue;
                    }
                    let mut across = p;
                    across[axis] += 1;
                    if grid.samples[grid.index(across)].is_set() == inside {
                        continue;
                    }
                    let mut previous_b = p;
                    let mut previous_c = p;
                    previous_b[b] -= 1;
                    previous_c[c] -= 1;
                    let mut previous_both = previous_b;
                    previous_both[c] -= 1;
                    let [a, b, c, d] = [previous_both, previous_c, p, previous_b]
                        .map(|p| vertex_by_cube[grid.index(p)]);
                    if inside {
                        indices.extend_from_slice(&[a, b, c, a, c, d]);
                    } else {
                        indices.extend_from_slice(&[a, c, b, a, d, c]);
                    }
                }
            }
        }
    }
    (vertices, indices)
}

fn corner_offset(i: usize) -> DVec3 {
    DVec3::new((i & 1) as f64, ((i >> 1) & 1) as f64, (i >> 2) as f64)
}

pub(super) fn proxy(grid: &Grid, triangle_budget: usize) -> (Vec<Position>, Vec<u32>) {
    let mut bins = [1; 3];
    loop {
        let axis = (0..3)
            .max_by_key(|&i| (grid.size[i] - 2) * 1024 / bins[i])
            .unwrap();
        let mut more = bins;
        more[axis] += 1;
        if more.iter().product::<usize>() > triangle_budget / 8 || more[axis] > grid.size[axis] - 2
        {
            break;
        }
        bins = more;
    }
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for z in 0..bins[2] {
        for y in 0..bins[1] {
            for x in 0..bins[0] {
                let bin = [x, y, z];
                let low: [usize; 3] =
                    std::array::from_fn(|i| 1 + bin[i] * (grid.size[i] - 2) / bins[i]);
                let high: [usize; 3] =
                    std::array::from_fn(|i| 1 + (bin[i] + 1) * (grid.size[i] - 2) / bins[i]);
                let mut min = DVec3::splat(f64::INFINITY);
                let mut max = DVec3::splat(f64::NEG_INFINITY);
                let mut weighted_center = DVec3::ZERO;
                let mut weight = 0.0;
                let mut count = 0;
                for z in low[2]..high[2] {
                    for y in low[1]..high[1] {
                        for x in low[0]..high[0] {
                            let sample = grid.samples[grid.index([x, y, z])];
                            if sample.is_set() {
                                let p = DVec3::new(x as f64, y as f64, z as f64);
                                min = min.min(p);
                                max = max.max(p);
                                weighted_center += p * sample.weight;
                                weight += sample.weight;
                                count += 1;
                            }
                        }
                    }
                }
                if count < 2 {
                    continue;
                }
                let center = min.midpoint(max).lerp(weighted_center / weight, 0.45);
                let base = vertices.len() as u32;
                for axis in 0..3 {
                    let mut negative = center;
                    let mut positive = center;
                    negative[axis] = min[axis] - 0.5;
                    positive[axis] = max[axis] + 0.5;
                    vertices.extend([grid.position(negative), grid.position(positive)]);
                }
                // Viewed from +X, -Y followed by -Z gives the outward
                // winding. The -X cap uses the reversed ring.
                let positive_ring = [base + 2, base + 4, base + 3, base + 5];
                let [a, b, c, d] = positive_ring;
                for (cap, ring) in [(base, [d, c, b, a]), (base + 1, positive_ring)] {
                    for i in 0..4 {
                        indices.extend_from_slice(&[cap, ring[i], ring[(i + 1) % 4]]);
                    }
                }
            }
        }
    }
    (vertices, indices)
}
