use serde::{Deserialize, Serialize};

use crate::{Space, WorldError, invalid};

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
            self.position(0, x) as f32,
            sample.height,
            self.position(1, z) as f32,
        ])
    }

    pub(crate) fn sample_index(&self, [x, z]: [u32; 2]) -> Option<usize> {
        let [width, depth] = self.dimensions;
        if x >= width || z >= depth {
            return None;
        }
        usize::try_from(u64::from(z) * u64::from(width) + u64::from(x)).ok()
    }

    pub(crate) fn coordinate(&self, index: usize) -> [u32; 2] {
        let width = self.dimensions[0] as usize;
        [(index % width) as u32, (index / width) as u32]
    }

    pub(crate) fn validate(&self) -> Result<(), WorldError> {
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
                let next = self.position(axis, index) as f32;
                if !next.is_finite() || next <= previous {
                    return Err(invalid("terrain grid coordinates cannot be represented"));
                }
                previous = next;
            }
        }
        Ok(())
    }

    pub(crate) fn check_bounds(&self, space: &Space) -> Result<(), WorldError> {
        let [x, z] = self.origin;
        let max_x = self.position(0, self.dimensions[0] - 1);
        let max_z = self.position(1, self.dimensions[1] - 1);
        let bounds = &space.bounds;
        if x < bounds.min[0]
            || z < bounds.min[2]
            || max_x > f64::from(bounds.max[0])
            || max_z > f64::from(bounds.max[2])
        {
            return Err(invalid(format!(
                "terrain extends outside space {}",
                space.id
            )));
        }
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

    fn position(&self, axis: usize, index: u32) -> f64 {
        f64::from(self.origin[axis]) + f64::from(self.spacing) * f64::from(index)
    }

    pub(crate) fn brush_changes(
        &self,
        space: &Space,
        brush: TerrainBrush,
    ) -> Result<Vec<SampleChange>, WorldError> {
        brush.validate()?;
        let [x, z] = brush.center.map(f64::from);
        let radius = f64::from(brush.radius);
        let spacing = f64::from(self.spacing);
        let range = |axis: usize, center: f64| {
            let offset = center - f64::from(self.origin[axis]);
            let last = f64::from(self.dimensions[axis] - 1);
            let min = ((offset - radius) / spacing)
                .ceil()
                .max(0.0)
                .min(last + 1.0);
            let max = ((offset + radius) / spacing).floor().max(-1.0).min(last);
            (min as i64)..=(max as i64)
        };
        let x_range = range(0, x);
        let mut changes = Vec::new();
        for row in range(1, z) {
            for column in x_range.clone() {
                let coordinate = [column as u32, row as u32];
                let distance = (self.position(0, coordinate[0]) - x)
                    .hypot(self.position(1, coordinate[1]) - z);
                if distance > radius {
                    continue;
                }
                let index = self.sample_index(coordinate).expect("brush stays in grid");
                let before = self.samples[index];
                let mut after = before;
                let weight = 1.0 - distance / radius;
                match brush.edit {
                    TerrainEdit::Height { delta } => {
                        after.height =
                            (f64::from(before.height) + f64::from(delta) * weight) as f32;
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
                    changes.push(SampleChange {
                        index,
                        before,
                        after,
                    });
                }
            }
        }
        Ok(changes)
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

#[derive(Clone, Copy, Debug)]
pub(crate) struct SampleChange {
    pub(crate) index: usize,
    pub(crate) before: TerrainSample,
    pub(crate) after: TerrainSample,
}
