use std::ops::Range;

use glam::{DVec3, Vec3};
use serde::{Deserialize, Serialize};

use crate::{
    Bounds, MeshSkin, Pose, SkinLayout, SkinRig, VertexInfluences, WorldError, invalid,
    resource_validation, validate_id, validate_payload_key,
};

const VERTEX_BYTES: u64 = 32;
const SKINNED_VERTEX_BYTES: usize = 56;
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tangents: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skin: Option<SkinLayout>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshLod {
    pub vertices: u32,
    pub indices: u32,
    /// Approximation error in local meters relative to LOD 0. A representation
    /// bake can estimate this from sampled visible coverage.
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
    /// Tangent XYZ and bitangent handedness. Empty for meshes without normal maps.
    #[serde(skip)]
    pub tangents: Vec<[f32; 4]>,
    pub indices: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skin: Option<MeshSkin>,
}

impl MeshAsset {
    pub fn validate(&self) -> Result<(), WorldError> {
        validate_id(&self.id)?;
        validate_payload_key(&self.key, ".mesh")?;
        validate_bounds(&self.bounds)?;
        if let Some(skin) = self.skin
            && (self.lods.len() != 1
                || skin.rig_bytes == 0
                || !(0.0..=f64::from(f32::MAX)).contains(&skin.palette_translation_bound)
                || !(1..=u32::from(u16::MAX) + 1).contains(&skin.joint_count))
        {
            return Err(invalid("invalid skinned mesh descriptor"));
        }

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
                if lod.error < finer.error {
                    return Err(invalid(format!(
                        "invalid LOD order for mesh {} at {level}",
                        self.id
                    )));
                }
            }
        }
        Ok(())
    }

    /// Skin matrices include the placement translation before the GPU blends them.
    /// Pad in local axes so the same box can be used for validation, picking and culling.
    pub fn local_bounds_at(&self, pose: Pose) -> Result<Bounds, WorldError> {
        let Some(skin) = self.skin else {
            return Ok(self.bounds);
        };
        if !pose.is_valid() {
            return Err(invalid("invalid skinned mesh placement pose"));
        }
        let translation = pose.position().as_dvec3();
        // Include the hierarchy, the four weighted world transforms and the final
        // vertex transform. A Euclidean magnitude covers rotation into any local axis.
        let pad = crate::skin::skin_roundoff(skin.joint_count, translation.length());
        if !(0.0..=f64::from(f32::MAX))
            .contains(&(translation.abs().max_element() + skin.palette_translation_bound + pad))
        {
            return Err(invalid("unrepresentable world skin palette translation"));
        }
        let pad = DVec3::splat(pad);
        let min = (Vec3::from_array(self.bounds.min).as_dvec3() - pad)
            .as_vec3()
            .to_array()
            .map(f32::next_down);
        let max = (Vec3::from_array(self.bounds.max).as_dvec3() + pad)
            .as_vec3()
            .to_array()
            .map(f32::next_up);
        let bounds = Bounds { min, max };
        validate_bounds(&bounds)?;
        Ok(bounds)
    }

    /// Check every rotated corner of the placement's actual local bounds.
    pub fn fits(&self, space_bounds: Bounds, pose: Pose) -> Result<bool, WorldError> {
        Ok(self
            .placement_corners(pose)?
            .all(|corner| space_bounds.contains(corner.to_array())))
    }

    pub(crate) fn placement_corners(
        &self,
        pose: Pose,
    ) -> Result<impl Iterator<Item = Vec3> + use<>, WorldError> {
        if !pose.is_valid() {
            return Err(invalid("invalid mesh placement pose"));
        }
        let bounds = self.local_bounds_at(pose)?;
        let [min_x, min_y, min_z] = bounds.min;
        let [max_x, max_y, max_z] = bounds.max;
        let rotation = pose.orientation();
        let position = pose.position();
        Ok([min_x, max_x].into_iter().flat_map(move |x| {
            [min_y, max_y].into_iter().flat_map(move |y| {
                [min_z, max_z]
                    .into_iter()
                    .map(move |z| position + rotation * Vec3::new(x, y, z))
            })
        }))
    }

    /// One interleaved vertex array, followed by u32 triangles and (for a
    /// skinned mesh) one exact-length UTF-8 rig object.
    pub fn range(&self, level: usize) -> Option<Range<u64>> {
        let stride = self.vertex_stride();
        let start = layout_size(self.lods.get(..level)?, stride)?;
        let mut end = start.checked_add(self.geometry_bytes(level)?)?;
        if level + 1 == self.lods.len() {
            end = end.checked_add(self.skin.map_or(0, |s| s.rig_bytes))?;
        }
        Some(start..end)
    }

    pub fn byte_len(&self) -> Option<u64> {
        layout_size(&self.lods, self.vertex_stride())?
            .checked_add(self.skin.map_or(0, |s| s.rig_bytes))
    }

    pub fn vertex_stride(&self) -> u64 {
        vertex_stride(self.skin.is_some(), self.tangents)
    }

    pub fn geometry_bytes(&self, level: usize) -> Option<u64> {
        self.lods.get(level)?.byte_len(self.vertex_stride())
    }

    /// Decodes bytes for exactly one level returned by `range`.
    pub fn decode_lod(&self, level: usize, bytes: &[u8]) -> Result<MeshGeometry, WorldError> {
        let lod = self
            .lods
            .get(level)
            .ok_or_else(|| invalid(format!("missing mesh LOD {level}")))?;
        lod.decode(&self.bounds, self.skin, self.tangents, bytes)
            .map_err(|error| resource_validation(&self.key, error))
    }
}

fn vertex_stride(skinned: bool, tangents: bool) -> u64 {
    let base = if skinned {
        SKINNED_VERTEX_BYTES as u64
    } else {
        VERTEX_BYTES
    };
    base + if tangents { 16 } else { 0 }
}

fn layout_size(lods: &[MeshLod], stride: u64) -> Option<u64> {
    lods.iter()
        .try_fold(0u64, |total, lod| total.checked_add(lod.byte_len(stride)?))
}

impl MeshLod {
    fn byte_len(self, stride: u64) -> Option<u64> {
        u64::from(self.vertices)
            .checked_mul(stride)?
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

    fn decode(
        self,
        bounds: &Bounds,
        layout: Option<SkinLayout>,
        has_tangents: bool,
        bytes: &[u8],
    ) -> Result<MeshGeometry, WorldError> {
        self.validate()?;
        let stride = vertex_stride(layout.is_some(), has_tangents);
        let geometry_bytes = self
            .byte_len(stride)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| invalid("mesh geometry exceeds address space"))?;
        let (geometry, rig_bytes) = bytes
            .split_at_checked(geometry_bytes)
            .ok_or_else(|| invalid("incorrect mesh LOD byte length"))?;
        if Some(rig_bytes.len()) != usize::try_from(layout.map_or(0, |l| l.rig_bytes)).ok() {
            return Err(invalid("incorrect mesh LOD byte length"));
        }
        let index_offset = usize::try_from(u64::from(self.vertices) * stride)
            .map_err(|_| invalid("mesh LOD vertex bytes exceed address space"))?;
        let (vertex_bytes, index_bytes) = geometry.split_at(index_offset);
        let (index_bytes, _) = index_bytes.as_chunks::<4>();

        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        vertices
            .try_reserve_exact(self.vertices as usize)
            .map_err(|error| invalid(format!("cannot allocate mesh LOD vertices: {error}")))?;
        indices
            .try_reserve_exact(index_bytes.len())
            .map_err(|error| invalid(format!("cannot allocate mesh LOD indices: {error}")))?;
        let mut skin = if let Some(layout) = layout {
            let rig = SkinRig::decode_mesh(rig_bytes, layout.joint_count)?;
            let mut influences = Vec::new();
            influences
                .try_reserve_exact(self.vertices as usize)
                .map_err(|e| invalid(format!("cannot allocate mesh influences: {e}")))?;
            Some(MeshSkin { rig, influences })
        } else {
            None
        };
        let mut tangents = Vec::new();
        if has_tangents {
            tangents
                .try_reserve_exact(self.vertices as usize)
                .map_err(|e| invalid(format!("cannot allocate mesh tangents: {e}")))?;
        }
        for bytes in vertex_bytes.chunks_exact(stride as usize) {
            let (base, fields) = bytes
                .split_first_chunk::<32>()
                .expect("validated vertex stride");
            vertices.push(MeshVertex::decode(base));
            let skin_fields = if has_tangents {
                let (tangent, rest) = fields.split_at(16);
                let words = tangent.as_chunks::<4>().0;
                tangents.push(std::array::from_fn(|i| f32::from_le_bytes(words[i])));
                rest
            } else {
                fields
            };
            if let Some(skin) = &mut skin {
                let (joints, weights) = skin_fields.split_at(8);
                let joints = joints.as_chunks::<2>().0;
                let weights = weights.as_chunks::<4>().0;
                skin.influences.push(VertexInfluences {
                    joints: std::array::from_fn(|i| u16::from_le_bytes(joints[i])),
                    weights: std::array::from_fn(|i| f32::from_le_bytes(weights[i])),
                });
            }
        }
        indices.extend(index_bytes.iter().copied().map(u32::from_le_bytes));
        let geometry = MeshGeometry {
            vertices,
            tangents,
            indices,
            skin,
        };
        geometry.validate_geometry(bounds, layout)?;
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
        self.validate_geometry(bounds, None)
    }

    fn validate_geometry(
        &self,
        bounds: &Bounds,
        layout: Option<SkinLayout>,
    ) -> Result<(), WorldError> {
        validate_bounds(bounds)?;
        let vertex_count = u32::try_from(self.vertices.len())
            .map_err(|_| invalid("mesh vertex count exceeds u32"))?;
        let index_count = u32::try_from(self.indices.len())
            .map_err(|_| invalid("mesh index count exceeds u32"))?;
        if vertex_count < 3 || !valid_index_count(index_count) {
            return Err(invalid("invalid mesh geometry counts"));
        }
        if !self.tangents.is_empty() && self.tangents.len() != self.vertices.len() {
            return Err(invalid("one tangent is required per mesh vertex"));
        }
        for (vertex, &[x, y, z, w]) in self.vertices.iter().zip(&self.tangents) {
            let tangent = Vec3::new(x, y, z);
            if (tangent.length() - 1.).abs() > NORMAL_LENGTH_TOLERANCE
                || !tangent.is_finite()
                || tangent.dot(Vec3::from_array(vertex.normal)).abs() > NORMAL_LENGTH_TOLERANCE
                || w.abs() != 1.
            {
                return Err(invalid("invalid mesh tangent frame"));
            }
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
        if let Some(skin) = &self.skin {
            let (envelope, palette_bound) = skin.measure_bounds(&self.vertices)?;
            if layout.is_some_and(|layout| {
                !(palette_bound..=f64::from(f32::MAX)).contains(&layout.palette_translation_bound)
            }) {
                return Err(invalid(
                    "descriptor does not cover the skin palette translation",
                ));
            }
            if !bounds.contains(envelope.min) || !bounds.contains(envelope.max) {
                return Err(invalid("mesh bounds exclude the animated envelope"));
            }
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
