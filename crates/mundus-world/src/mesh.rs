use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::{Bounds, WorldError, invalid, resource_validation, validate_id, validate_payload_key};

const VERTEX_BYTES: u64 = 32;
const INDEX_BYTES: u64 = 4;
const NORMAL_LENGTH_TOLERANCE: f32 = 0.01;

/// One local-space mesh. LODs are stored consecutively from finest to coarsest.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshAsset {
    pub id: String,
    pub key: String,
    pub bounds: Bounds,
    pub lods: Vec<MeshLod>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshLod {
    pub vertices: u32,
    pub indices: u32,
    /// Simplification error in local meters relative to LOD 0.
    pub error: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshVertex {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub uv: [f32; 2],
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshGeometry {
    pub vertices: Vec<MeshVertex>,
    pub indices: Vec<u32>,
}

impl MeshAsset {
    pub fn validate(&self) -> Result<(), WorldError> {
        validate_id(&self.id)?;
        validate_payload_key(&self.key, ".mesh")?;
        validate_bounds(&self.bounds)?;

        if self.lods.is_empty() || self.byte_len().is_none() {
            return Err(invalid(format!(
                "invalid payload layout for mesh {}",
                self.id
            )));
        }
        if self.lods[0].error != 0.0 {
            return Err(invalid(format!(
                "mesh {} LOD 0 must have zero error",
                self.id
            )));
        }
        for (level, lod) in self.lods.iter().enumerate() {
            lod.validate()?;
            if level > 0 {
                let finer = self.lods[level - 1];
                if lod.indices >= finer.indices || lod.error < finer.error {
                    return Err(invalid(format!(
                        "invalid LOD order for mesh {} at {level}",
                        self.id
                    )));
                }
            }
        }
        Ok(())
    }

    /// Each range starts with interleaved little-endian f32 vertices, followed by
    /// little-endian u32 triangle indices.
    pub fn range(&self, level: usize) -> Option<Range<u64>> {
        let start = layout_size(self.lods.get(..level)?)?;
        let end = start.checked_add(self.lods.get(level)?.byte_len()?)?;
        Some(start..end)
    }

    pub fn byte_len(&self) -> Option<u64> {
        layout_size(&self.lods)
    }

    /// Decodes bytes for exactly one level returned by `range`.
    pub fn decode_lod(&self, level: usize, bytes: &[u8]) -> Result<MeshGeometry, WorldError> {
        let lod = self
            .lods
            .get(level)
            .ok_or_else(|| invalid(format!("missing mesh LOD {level}")))?;
        lod.decode(&self.bounds, bytes)
            .map_err(|error| resource_validation(&self.key, error))
    }
}

fn layout_size(lods: &[MeshLod]) -> Option<u64> {
    lods.iter()
        .try_fold(0u64, |total, lod| total.checked_add(lod.byte_len()?))
}

impl MeshLod {
    fn byte_len(self) -> Option<u64> {
        u64::from(self.vertices)
            .checked_mul(VERTEX_BYTES)?
            .checked_add(u64::from(self.indices).checked_mul(INDEX_BYTES)?)
    }

    fn validate(self) -> Result<(), WorldError> {
        if self.vertices < 3 || !valid_index_count(self.indices) {
            return Err(invalid("invalid mesh LOD counts"));
        }
        if !self.error.is_finite() || self.error < 0.0 {
            return Err(invalid("invalid mesh LOD error"));
        }
        Ok(())
    }

    fn decode(self, bounds: &Bounds, bytes: &[u8]) -> Result<MeshGeometry, WorldError> {
        self.validate()?;
        if self.byte_len().and_then(|len| usize::try_from(len).ok()) != Some(bytes.len()) {
            return Err(invalid("incorrect mesh LOD byte length"));
        }
        let index_offset = usize::try_from(u64::from(self.vertices) * VERTEX_BYTES)
            .map_err(|_| invalid("mesh LOD vertex bytes exceed address space"))?;
        let (vertex_bytes, index_bytes) = bytes.split_at(index_offset);
        let (vertex_bytes, _) = vertex_bytes.as_chunks::<32>();
        let (index_bytes, _) = index_bytes.as_chunks::<4>();

        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        vertices
            .try_reserve_exact(vertex_bytes.len())
            .map_err(|error| invalid(format!("cannot allocate mesh LOD vertices: {error}")))?;
        indices
            .try_reserve_exact(index_bytes.len())
            .map_err(|error| invalid(format!("cannot allocate mesh LOD indices: {error}")))?;
        vertices.extend(vertex_bytes.iter().map(MeshVertex::decode));
        indices.extend(index_bytes.iter().copied().map(u32::from_le_bytes));
        let geometry = MeshGeometry { vertices, indices };
        geometry.validate(bounds)?;
        Ok(geometry)
    }
}

impl MeshVertex {
    fn decode(bytes: &[u8; 32]) -> Self {
        let (fields, _) = bytes.as_chunks::<4>();
        let [x, y, z, nx, ny, nz, u, v] =
            std::array::from_fn(|index| f32::from_le_bytes(fields[index]));
        Self {
            position: [x, y, z],
            normal: [nx, ny, nz],
            uv: [u, v],
        }
    }
}

impl MeshGeometry {
    pub fn validate(&self, bounds: &Bounds) -> Result<(), WorldError> {
        validate_bounds(bounds)?;
        let vertex_count = u32::try_from(self.vertices.len())
            .map_err(|_| invalid("mesh vertex count exceeds u32"))?;
        let index_count = u32::try_from(self.indices.len())
            .map_err(|_| invalid("mesh index count exceeds u32"))?;
        if vertex_count < 3 || !valid_index_count(index_count) {
            return Err(invalid("invalid mesh geometry counts"));
        }
        for (index, vertex) in self.vertices.iter().enumerate() {
            if !bounds.contains(vertex.position) {
                return Err(invalid(format!(
                    "mesh vertex {index} has a position outside its bounds"
                )));
            }
            let length_squared: f32 = vertex.normal.into_iter().map(|value| value * value).sum();
            if !(1.0 - NORMAL_LENGTH_TOLERANCE..=1.0 + NORMAL_LENGTH_TOLERANCE)
                .contains(&length_squared.sqrt())
            {
                return Err(invalid(format!(
                    "mesh vertex {index} has an invalid unit normal"
                )));
            }
            if !vertex.uv.into_iter().all(f32::is_finite) {
                return Err(invalid(format!("mesh vertex {index} has a non-finite UV")));
            }
        }
        if let Some(index) = self.indices.iter().find(|&&index| index >= vertex_count) {
            return Err(invalid(format!(
                "mesh index {index} is outside {vertex_count} vertices"
            )));
        }
        Ok(())
    }
}

fn validate_bounds(bounds: &Bounds) -> Result<(), WorldError> {
    if bounds
        .min
        .into_iter()
        .zip(bounds.max)
        .all(|(min, max)| min.is_finite() && max.is_finite() && min <= max)
    {
        Ok(())
    } else {
        Err(invalid("invalid mesh bounds"))
    }
}

fn valid_index_count(count: u32) -> bool {
    count != 0 && count.is_multiple_of(3)
}
