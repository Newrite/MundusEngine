use serde::{Deserialize, Serialize};

use crate::{Space, TerrainLayout, WorldError, invalid};

/// A uniform XZ grid. Cells on either side of any tile boundary use the same samples.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Terrain {
    pub origin: [f32; 2],
    pub spacing: f32,
    pub dimensions: [u32; 2],
    /// Row-major samples, with X changing fastest.
    pub samples: Vec<TerrainSample>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerrainSample {
    pub height: f32,
    /// A categorical material value shared by all cells that use this sample.
    pub material: u16,
}

impl TerrainSample {
    /// Identity of the source values encoded by terrain geometry and its dependency hashes.
    pub fn same_source(self, other: Self) -> bool {
        self.height.to_bits() == other.height.to_bits() && self.material == other.material
    }
}

/// Effective values of one changed terrain sample in the current operation's direction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainSampleChange {
    pub coordinate: [u32; 2],
    pub before: TerrainSample,
    pub after: TerrainSample,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainSurface {
    pub height: f32,
    pub material: u16,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainBrush {
    pub center: [f32; 2],
    pub radius: f32,
    pub edit: TerrainEdit,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TerrainEdit {
    Height { delta: f32 },
    Smooth { strength: f32 },
    Paint { material: u16 },
}

impl Terrain {
    pub fn sample(&self, coordinate: [u32; 2]) -> Option<TerrainSample> {
        self.sample_index(coordinate)
            .and_then(|index| self.samples.get(index).copied())
    }

    /// Space-local XYZ position of a sample shared by the neighbouring cells.
    pub fn sample_position(&self, [x, z]: [u32; 2]) -> Option<[f32; 3]> {
        let sample = self.sample([x, z])?;
        Some([
            self.axis_position(0, x),
            sample.height,
            self.axis_position(1, z),
        ])
    }

    /// Sample the same two triangles per cell as the terrain mesh.
    ///
    /// The vertex with the greatest barycentric weight supplies the material.
    /// On ties, the first vertex in winding order wins.
    pub fn surface_at(&self, [x, z]: [f32; 2]) -> Option<TerrainSurface> {
        let [last_x, last_z] = self.dimensions.map(|count| count.saturating_sub(1));
        let (column, u) = surface_axis(0, last_x, x, |index| self.axis_position(0, index))?;
        let (row, v) = surface_axis(0, last_z, z, |index| self.axis_position(1, index))?;
        sample_surface([column, row], [u, v], |coordinate| self.sample(coordinate))
    }

    pub(crate) fn sample_index(&self, [x, z]: [u32; 2]) -> Option<usize> {
        let [width, depth] = self.dimensions;
        if x >= width || z >= depth {
            return None;
        }
        usize::try_from(u64::from(z) * u64::from(width) + u64::from(x)).ok()
    }

    pub fn validate(&self) -> Result<(), WorldError> {
        let [width, depth] = self.dimensions;
        let count = usize::try_from(u64::from(width) * u64::from(depth));
        if width < 2
            || depth < 2
            || count != Ok(self.samples.len())
            || !(self.spacing.is_finite() && self.spacing > 0.0)
            || !self.origin.into_iter().all(f32::is_finite)
            || self.samples.iter().any(|sample| !sample.height.is_finite())
        {
            return Err(invalid("invalid terrain grid, dimensions, or sample data"));
        }
        for (axis, count) in self.dimensions.into_iter().enumerate() {
            let mut previous = self.origin[axis];
            for index in 1..count {
                let next = self.axis_position(axis, index);
                if !next.is_finite() || next <= previous {
                    return Err(invalid("terrain grid coordinates cannot be represented"));
                }
                previous = next;
            }
        }
        Ok(())
    }

    pub fn check_bounds(&self, space: &Space) -> Result<(), WorldError> {
        TerrainLayout::from(self).check_bounds(space)?;
        for sample in &self.samples {
            Self::check_height(sample.height, space)?;
        }
        Ok(())
    }

    pub(crate) fn check_height(height: f32, space: &Space) -> Result<(), WorldError> {
        if (space.bounds.min[1]..=space.bounds.max[1]).contains(&height) {
            return Ok(());
        }
        Err(invalid(format!(
            "terrain height {height} is outside space {}",
            space.id
        )))
    }

    fn axis_position(&self, axis: usize, index: u32) -> f32 {
        grid_axis_position(self.origin[axis], self.spacing, index)
    }

    fn partition_axis(&self, axis: usize, before: impl Fn(f64) -> bool) -> u32 {
        partition_axis(0, self.dimensions[axis], |index| {
            before(f64::from(self.axis_position(axis, index)))
        })
    }

    pub(crate) fn brush_stroke_changes(
        &self,
        space: &Space,
        centers: &[[f32; 2]],
        radius: f32,
        edit: TerrainEdit,
    ) -> Result<Vec<TerrainSampleChange>, WorldError> {
        let Some(&first) = centers.first() else {
            return Ok(Vec::new());
        };
        TerrainBrush {
            center: first,
            radius,
            edit,
        }
        .validate()?;
        if centers.iter().flatten().any(|point| !point.is_finite()) {
            return Err(invalid("invalid terrain stroke point"));
        }

        let radius = f64::from(radius);
        let mut distances = std::collections::BTreeMap::<[u32; 2], f64>::new();
        let segments = std::iter::once([first, first])
            .take(usize::from(centers.len() == 1))
            .chain(centers.windows(2).map(|pair| [pair[0], pair[1]]));
        for [start, end] in segments {
            let from = start.map(f64::from);
            let to = end.map(f64::from);
            let direction = [to[0] - from[0], to[1] - from[1]];
            let length_squared = direction[0].powi(2) + direction[1].powi(2);
            let rows = self.brush_axis_range(1, from[1].min(to[1]), from[1].max(to[1]), radius);
            for row in rows {
                let z = f64::from(self.axis_position(1, row));
                // Consider only the part of the segment that can reach this row.
                let [a, b] = if direction[1] == 0. {
                    [from[0], to[0]]
                } else {
                    [z - radius, z + radius].map(|edge| {
                        from[0] + direction[0] * ((edge - from[1]) / direction[1]).clamp(0., 1.)
                    })
                };
                for column in self.brush_axis_range(0, a.min(b), a.max(b), radius) {
                    let x = f64::from(self.axis_position(0, column));
                    let offset = [x - from[0], z - from[1]];
                    let along = if length_squared == 0. {
                        0.
                    } else {
                        ((offset[0] * direction[0] + offset[1] * direction[1]) / length_squared)
                            .clamp(0., 1.)
                    };
                    let distance_squared = (offset[0] - direction[0] * along).powi(2)
                        + (offset[1] - direction[1] * along).powi(2);
                    if distance_squared <= radius * radius {
                        distances
                            .entry([row, column])
                            .and_modify(|distance| {
                                *distance = distance.min(distance_squared);
                            })
                            .or_insert(distance_squared);
                    }
                }
            }
        }

        let mut changes = Vec::new();
        for ([row, column], distance_squared) in distances {
            let coordinate = [column, row];
            let before = self.sample(coordinate).expect("brush stays in grid");
            let mut after = before;
            let weight = 1.0 - distance_squared.sqrt() / radius;
            match edit {
                TerrainEdit::Height { delta } => {
                    after.height = (f64::from(before.height) + f64::from(delta) * weight) as f32;
                }
                TerrainEdit::Smooth { strength } => {
                    let start = f64::from(before.height);
                    let average = self.neighbor_average(coordinate);
                    after.height =
                        (start + (average - start) * weight * f64::from(strength)) as f32;
                }
                TerrainEdit::Paint { material } => after.material = material,
            }
            if after != before {
                Self::check_height(after.height, space)?;
                changes.push(TerrainSampleChange {
                    coordinate,
                    before,
                    after,
                });
            }
        }
        Ok(changes)
    }

    fn brush_axis_range(
        &self,
        axis: usize,
        first: f64,
        last: f64,
        radius: f64,
    ) -> std::ops::Range<u32> {
        let first = self.partition_axis(axis, |position| position < first - radius);
        let end = self.partition_axis(axis, |position| position <= last + radius);
        first..end
    }

    fn neighbor_average(&self, [x, z]: [u32; 2]) -> f64 {
        let [width, depth] = self.dimensions;
        let mut total = 0.0;
        let mut count = 0;
        for row in z.saturating_sub(1)..=(z + 1).min(depth - 1) {
            for column in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                let index = self
                    .sample_index([column, row])
                    .expect("neighbor stays in grid");
                total += f64::from(self.samples[index].height);
                count += 1;
            }
        }
        total / f64::from(count)
    }
}

impl TerrainBrush {
    fn validate(self) -> Result<(), WorldError> {
        let valid_edit = match self.edit {
            TerrainEdit::Height { delta } => delta.is_finite(),
            TerrainEdit::Smooth { strength } => (0.0..=1.0).contains(&strength),
            TerrainEdit::Paint { .. } => true,
        };
        if self.center.into_iter().all(f32::is_finite)
            && self.radius.is_finite()
            && self.radius > 0.0
            && valid_edit
        {
            return Ok(());
        }
        Err(invalid("invalid terrain brush"))
    }
}

pub(crate) fn grid_axis_position(origin: f32, spacing: f32, index: u32) -> f32 {
    (f64::from(origin) + f64::from(spacing) * f64::from(index)) as f32
}

pub(crate) fn surface_axis(
    first: u32,
    last: u32,
    position: f32,
    sample_position: impl Fn(u32) -> f32,
) -> Option<(u32, f64)> {
    if first == last || !(sample_position(first)..=sample_position(last)).contains(&position) {
        return None;
    }
    let position = f64::from(position);
    let after = partition_axis(first, last + 1, |index| {
        f64::from(sample_position(index)) <= position
    });
    let cell = after.checked_sub(1)?.min(last - 1);
    let start = f64::from(sample_position(cell));
    let end = f64::from(sample_position(cell + 1));
    (end > start).then(|| (cell, (position - start) / (end - start)))
}

// Find the end of the prefix matching the predicate among the published coordinates.
fn partition_axis(mut start: u32, mut end: u32, before: impl Fn(u32) -> bool) -> u32 {
    while start < end {
        let middle = start + (end - start) / 2;
        if before(middle) {
            start = middle + 1;
        } else {
            end = middle;
        }
    }
    start
}

pub(crate) fn sample_surface(
    [column, row]: [u32; 2],
    [u, v]: [f64; 2],
    sample: impl Fn([u32; 2]) -> Option<TerrainSample>,
) -> Option<TerrainSurface> {
    let north_east = [column + 1, row];
    let south_west = [column, row + 1];
    let sum = u + v;
    let (triangle, weights) = if sum <= 1.0 {
        ([[column, row], south_west, north_east], [1.0 - sum, v, u])
    } else {
        (
            [north_east, south_west, [column + 1, row + 1]],
            [1.0 - v, 1.0 - u, sum - 1.0],
        )
    };
    let [a, b, c] = triangle.map(sample);
    let samples = [a?, b?, c?];
    let mut dominant = 0;
    let mut height = 0.0;
    for (index, (sample, weight)) in samples.iter().zip(weights).enumerate() {
        if weight > weights[dominant] {
            dominant = index;
        }
        height += weight * f64::from(sample.height);
    }
    Some(TerrainSurface {
        height: height as f32,
        material: samples[dominant].material,
    })
}

#[cfg(test)]
mod stroke_tests {
    use super::*;
    use crate::Bounds;

    #[test]
    fn swept_brush_changes_each_sample_once_and_follows_the_path() {
        let terrain = Terrain {
            origin: [0.; 2],
            spacing: 1.,
            dimensions: [9, 9],
            samples: vec![
                TerrainSample {
                    height: 0.,
                    material: 0
                };
                81
            ],
        };
        let space = Space {
            id: "courtyard".into(),
            scene: "courtyard.scene".into(),
            bounds: Bounds {
                min: [0., -5., 0.],
                max: [8., 5., 8.],
            },
        };
        let changes = terrain
            .brush_stroke_changes(
                &space,
                &[[1., 1.], [7., 1.], [7., 7.]],
                1.25,
                TerrainEdit::Height { delta: 1. },
            )
            .unwrap();
        assert_eq!(changes.iter().filter(|c| c.coordinate == [7, 1]).count(), 1);
        assert!(
            changes
                .iter()
                .any(|c| c.coordinate == [4, 1] && c.after.height == 1.)
        );
        assert!(
            changes
                .iter()
                .any(|c| c.coordinate == [7, 4] && c.after.height == 1.)
        );
        assert!(!changes.iter().any(|c| c.coordinate == [4, 4]));
    }
}
