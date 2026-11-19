use serde::{Deserialize, Serialize};

use crate::{Space, WorldError, invalid, valid_color};

/// Directional illumination in the containing space.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Sun {
    /// Space-local direction in which the light travels.
    pub direction: [f32; 3],
    pub color: [f32; 3],
    pub illuminance: f32,
    pub shadows: bool,
    pub shadow_distance: f32,
}

/// A finite, authored surface with space-local vertices and upward-facing triangles.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WaterSurface {
    pub id: String,
    pub vertices: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
    pub color: [f32; 3],
    pub opacity: f32,
    pub flow: [f32; 2],
    pub wave_scale: f32,
}

/// A space-local XZ region for deterministic grass placement on terrain.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrassPatch {
    pub id: String,
    pub min: [f32; 2],
    pub max: [f32; 2],
    pub density: f32,
    pub seed: u64,
    pub blade_height: [f32; 2],
    pub blade_width: f32,
    pub color: [f32; 3],
    /// An empty list allows every terrain material.
    pub terrain_materials: Vec<u16>,
}

impl Sun {
    pub(crate) fn validate(self, space: &str) -> Result<(), WorldError> {
        if self.direction.into_iter().all(f32::is_finite)
            && self.direction != [0.0; 3]
            && valid_color(self.color)
            && positive(self.illuminance)
            && positive(self.shadow_distance)
        {
            return Ok(());
        }
        Err(invalid(format!("invalid sun in space {space}")))
    }
}

impl WaterSurface {
    pub(crate) fn validate(&self) -> Result<(), WorldError> {
        if self.vertices.len() < 3
            || self.triangles.is_empty()
            || !self
                .vertices
                .iter()
                .flatten()
                .all(|value| value.is_finite())
            || !valid_color(self.color)
            || !(0.0..=1.0).contains(&self.opacity)
            || !self.flow.into_iter().all(f32::is_finite)
            || !positive(self.wave_scale)
        {
            return Err(invalid(format!("invalid water surface {}", self.id)));
        }
        for (triangle_index, triangle) in self.triangles.iter().enumerate() {
            let [Some(a), Some(b), Some(c)] =
                triangle.map(|index| self.vertices.get(index as usize))
            else {
                return Err(invalid(format!(
                    "water surface {} triangle {triangle_index} vertex index is out of bounds",
                    self.id
                )));
            };
            let [ax, _, az] = a.map(f64::from);
            let [bx, _, bz] = b.map(f64::from);
            let [cx, _, cz] = c.map(f64::from);
            let normal_y = (bz - az) * (cx - ax) - (bx - ax) * (cz - az);
            if normal_y <= 0.0 {
                return Err(invalid(format!(
                    "water surface {} triangle {triangle_index} must have upward winding",
                    self.id
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn check_bounds(&self, space: &Space) -> Result<(), WorldError> {
        if self
            .vertices
            .iter()
            .all(|point| space.bounds.contains(*point))
        {
            return Ok(());
        }
        Err(invalid(format!(
            "water surface {} extends outside space {}",
            self.id, space.id
        )))
    }
}

impl GrassPatch {
    pub(crate) fn validate(&self) -> Result<(), WorldError> {
        if self
            .min
            .into_iter()
            .zip(self.max)
            .all(|(min, max)| min.is_finite() && max.is_finite() && min < max)
            && positive(self.density)
            && self.blade_height.into_iter().all(positive)
            && self.blade_height[0] <= self.blade_height[1]
            && positive(self.blade_width)
            && valid_color(self.color)
        {
            return Ok(());
        }
        Err(invalid(format!("invalid grass patch {}", self.id)))
    }

    pub(crate) fn check_bounds(&self, space: &Space) -> Result<(), WorldError> {
        if [0, 2]
            .into_iter()
            .zip(self.min)
            .zip(self.max)
            .all(|((axis, min), max)| {
                min >= space.bounds.min[axis] && max <= space.bounds.max[axis]
            })
        {
            return Ok(());
        }
        Err(invalid(format!(
            "grass patch {} extends outside space {}",
            self.id, space.id
        )))
    }
}

fn positive(value: f32) -> bool {
    value.is_finite() && value > 0.0
}
