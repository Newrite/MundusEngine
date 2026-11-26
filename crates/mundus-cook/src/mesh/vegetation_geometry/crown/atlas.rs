use std::collections::VecDeque;

use glam::{DVec3, Vec3};
use image::RgbaImage;
use mundus_world::{Bounds, MeshGeometry};

use super::{Grid, Sample};

const TILE: u32 = 32;
const GUTTER: u32 = 4;
const INTERIOR: u32 = TILE - 2 * GUTTER;
const COLUMNS: u32 = 4;
const ROWS: u32 = 2;

pub(super) struct Atlas {
    pub image: RgbaImage,
    pub projection: Projection,
}

#[derive(Clone, Copy)]
pub(super) struct Projection {
    min: DVec3,
    extent: DVec3,
}

pub(super) fn chart(normal: DVec3) -> usize {
    let axis = normal.abs().max_position();
    axis * 2 + usize::from(normal[axis] >= 0.0)
}

impl Atlas {
    pub(super) fn bake(grid: &Grid) -> Self {
        let mut average = Sample::default();
        for sample in &grid.samples {
            average.weight += sample.weight;
            for (sum, value) in average.color.iter_mut().zip(sample.color) {
                *sum += value;
            }
        }
        let mut image = RgbaImage::from_pixel(COLUMNS * TILE, ROWS * TILE, average.rgba());
        for chart in 0..6 {
            let axis = chart / 2;
            let horizontal = (axis + 1) % 3;
            let vertical = (axis + 2) % 3;
            let width = grid.size[horizontal];
            let height = grid.size[vertical];
            let mut pixels = vec![None; width * height];
            for y in 0..height {
                for x in 0..width {
                    let mut cell = [0; 3];
                    cell[horizontal] = x;
                    cell[vertical] = y;
                    // Project the nearest occupied sample in each direction.
                    for depth in 0..grid.size[axis] {
                        cell[axis] = if chart % 2 == 0 {
                            depth
                        } else {
                            grid.size[axis] - 1 - depth
                        };
                        let sample = grid.samples[grid.index(cell)];
                        if sample.is_set() {
                            pixels[y * width + x] = Some(sample.rgba());
                            break;
                        }
                    }
                }
            }
            // Pull neighboring colors into empty texels. The geometry owns
            // coverage, and chart borders need valid colors for filtered mips.
            extend(&mut pixels, width, height);
            let [tile_x, tile_y] = tile(chart);
            for y in 0..TILE {
                for x in 0..TILE {
                    let pixel_x = nearest(x, width);
                    let pixel_y = nearest(y, height);
                    if let Some(pixel) = pixels[pixel_y * width + pixel_x] {
                        image.put_pixel(tile_x + x, tile_y + y, pixel);
                    }
                }
            }
        }
        Self {
            image,
            projection: Projection {
                min: grid.min,
                extent: grid.extent,
            },
        }
    }
}

impl Projection {
    pub(super) fn recognize(
        mesh: &MeshGeometry,
        bounds: Bounds,
        dimensions: [u32; 2],
    ) -> Option<Self> {
        let min = Vec3::from_array(bounds.min).as_dvec3();
        let extent = Vec3::from_array(bounds.max).as_dvec3() - min;
        if dimensions != [COLUMNS * TILE, ROWS * TILE] || extent.min_element() <= 0.0 {
            return None;
        }
        let projection = Self { min, extent };
        mesh.indices
            .as_chunks::<3>()
            .0
            .iter()
            .all(|&triangle| {
                let corners = triangle.map(|index| mesh.vertices[index as usize]);
                let [a, b, c] = corners.map(|corner| Vec3::from_array(corner.position).as_dvec3());
                let normal = (b - a).cross(c - a);
                normal.length_squared() > 0.0
                    && corners.iter().zip([a, b, c]).all(|(corner, position)| {
                        let uv = projection.uv(chart(normal), position);
                        uv.into_iter().zip(corner.uv).all(|(expected, actual)| {
                            (expected - actual).abs() <= 2.0 * f32::EPSILON
                        })
                    })
            })
            .then_some(projection)
    }

    pub(super) fn uv(&self, chart: usize, p: DVec3) -> [f32; 2] {
        let fraction = ((p - self.min) / self.extent).clamp(DVec3::ZERO, DVec3::ONE);
        let axis = chart / 2;
        let [tile_x, tile_y] = tile(chart);
        let px =
            f64::from(tile_x + GUTTER) + 0.5 + fraction[(axis + 1) % 3] * f64::from(INTERIOR - 1);
        let py =
            f64::from(tile_y + GUTTER) + 0.5 + fraction[(axis + 2) % 3] * f64::from(INTERIOR - 1);
        [
            (px / f64::from(COLUMNS * TILE)) as f32,
            (py / f64::from(ROWS * TILE)) as f32,
        ]
    }
}

fn tile(chart: usize) -> [u32; 2] {
    let chart = chart as u32;
    [chart % COLUMNS * TILE, chart / COLUMNS * TILE]
}

fn nearest(p: u32, samples: usize) -> usize {
    let p = p.saturating_sub(GUTTER).min(INTERIOR - 1) as usize;
    let last = (INTERIOR - 1) as usize;
    (p * (samples - 1) + last / 2) / last
}

fn extend<T: Copy>(pixels: &mut [Option<T>], width: usize, height: usize) {
    let mut jobs = VecDeque::new();
    jobs.extend(
        pixels
            .iter()
            .enumerate()
            .filter_map(|(index, p)| p.is_some().then_some(index)),
    );
    while let Some(index) = jobs.pop_front() {
        let x = index % width;
        let y = index / width;
        let neighbors = [
            (x > 0).then(|| index - 1),
            (x + 1 < width).then(|| index + 1),
            (y > 0).then(|| index - width),
            (y + 1 < height).then(|| index + width),
        ];
        for next in neighbors.into_iter().flatten() {
            if pixels[next].is_none() {
                pixels[next] = pixels[index];
                jobs.push_back(next);
            }
        }
    }
}
