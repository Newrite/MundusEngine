//! A position-only opaque canopy product owned by an authenticated forest tier.

use mundus_vfs::ResourceFingerprint;
use serde::{Deserialize, Serialize};

mod catalogue;
pub(crate) use catalogue::CanopyCatalogueRecord;
pub use catalogue::{
    ForestCanopyBase, ForestCanopyCatalogue, ForestCanopyCell, ForestCanopyPage,
    ForestCanopyRegion, ForestCanopyRegionBuild,
};

use super::forest_geometry::ForestGeometry;
use super::node_packet::tier::{NodeTierDraw, NodeTierPayload, NodeTierPlan};
use super::{HlodNode, HlodRequest};
use crate::{BaseAlpha, Bounds, Record, WorldError, invalid};

pub const FOREST_CANOPY_RECIPE_KEY: &str = "settings/forest-canopy.json";
pub const FOREST_CANOPY_RECIPE_BYTES: u64 = 64 << 10;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ForestCanopyMesh {
    pub key: String,
    pub body: NodeTierPayload,
    pub vertices: u32,
    pub indices: u32,
    pub origin: [f32; 3],
    pub bounds: Bounds,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ForestCanopyQuality {
    pub sample_spacing_meters: f64,
    pub directions: u32,
    pub worst_missing_coverage: f64,
    pub worst_added_coverage: f64,
    pub min_world_units_per_texel: f64,
    pub light_elevation_degrees: [f64; 2],
}

#[derive(Clone, Debug)]
pub struct ForestCanopyProxy {
    pub mesh: ForestCanopyMesh,
    pub quality: ForestCanopyQuality,
    /// Each ordinal owns every canonical run in the identified rigid draw.
    pub source_draws: Vec<u32>,
    node: HlodNode,
    request: HlodRequest,
    tier: NodeTierPayload,
    fingerprint: ResourceFingerprint,
    recipe_fingerprint: ResourceFingerprint,
}

impl ForestCanopyProxy {
    pub fn node(&self) -> HlodNode {
        self.node
    }

    pub fn request(&self) -> HlodRequest {
        self.request
    }

    pub fn fingerprint(&self) -> ResourceFingerprint {
        self.fingerprint
    }

    pub fn recipe_fingerprint(&self) -> ResourceFingerprint {
        self.recipe_fingerprint
    }
}

/// A completed attempt is reusable even when the fit declines substitution.
pub enum ForestCanopyOutcome {
    Ready(ForestCanopyProxy),
    Declined,
}

pub struct ForestCanopyMeshData {
    pub positions: Vec<[f32; 3]>,
    pub indices: Vec<u32>,
}

pub struct ForestCanopyBuild {
    pub mesh: ForestCanopyMeshData,
    pub origin: [f32; 3],
    pub quality: ForestCanopyQuality,
    pub source_draws: Vec<u32>,
}

impl ForestCanopyMeshData {
    fn bounds(&self) -> Result<Bounds, WorldError> {
        if self.positions.len() < 3
            || self.indices.is_empty()
            || !self.indices.len().is_multiple_of(3)
            || self
                .indices
                .iter()
                .any(|&index| index as usize >= self.positions.len())
            || self
                .indices
                .chunks_exact(3)
                .any(|face| face[0] == face[1] || face[0] == face[2] || face[1] == face[2])
        {
            return Err(invalid("invalid canopy triangle indices"));
        }
        let first = self.positions[0];
        let mut bounds = Bounds {
            min: first,
            max: first,
        };
        for position in &self.positions {
            for (axis, &value) in position.iter().enumerate() {
                if !value.is_finite() {
                    return Err(invalid("non-finite canopy vertex"));
                }
                bounds.min[axis] = bounds.min[axis].min(value);
                bounds.max[axis] = bounds.max[axis].max(value);
            }
        }
        Ok(bounds)
    }

    pub(crate) fn encode(&self, max_bytes: u64) -> Result<(Vec<u8>, Bounds), WorldError> {
        let bounds = self.bounds()?;
        let vertices = u32::try_from(self.positions.len())
            .map_err(|_| invalid("canopy mesh vertex count exceeds u32"))?;
        let indices = u32::try_from(self.indices.len())
            .map_err(|_| invalid("canopy mesh index count exceeds u32"))?;
        let len = mesh_bytes(vertices, indices);
        if len > max_bytes || len > isize::MAX as u64 {
            return Err(invalid("canopy mesh exceeds its product byte grant"));
        }
        let mut bytes = Vec::with_capacity(len as usize);
        for &value in self.positions.iter().flatten() {
            bytes.extend(value.to_le_bytes());
        }
        for &value in &self.indices {
            bytes.extend(value.to_le_bytes());
        }
        Ok((bytes, bounds))
    }

    pub(crate) fn decode(mesh: &ForestCanopyMesh, bytes: &[u8]) -> Result<Self, WorldError> {
        if mesh_bytes(mesh.vertices, mesh.indices) != bytes.len() as u64 {
            return Err(invalid("canopy mesh disagrees with its recorded length"));
        }
        let vertex_bytes = mesh.vertices as usize * 12;
        let positions = bytes[..vertex_bytes]
            .chunks_exact(12)
            .map(|vertex| {
                std::array::from_fn(|axis| {
                    let offset = axis * 4;
                    f32::from_le_bytes(vertex[offset..offset + 4].try_into().unwrap())
                })
            })
            .collect();
        let indices = bytes[vertex_bytes..]
            .chunks_exact(4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        let result = Self { positions, indices };
        if result.bounds()? != mesh.bounds {
            return Err(invalid("canopy mesh disagrees with its recorded bounds"));
        }
        Ok(result)
    }
}

pub(crate) fn mesh_bytes(vertices: u32, indices: u32) -> u64 {
    12 * u64::from(vertices) + 4 * u64::from(indices)
}

fn canopy_draw(draw: &NodeTierDraw, geometry: &ForestGeometry) -> bool {
    geometry.assets().iter().any(|asset| {
        matches!(asset.alpha, BaseAlpha::Opaque {} | BaseAlpha::Mask { .. })
            && draw.binding.mesh == asset.mesh.id
            && draw.binding.mesh_body == asset.mesh_body.resource().into()
            && draw.binding.material == asset.source_material
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CanopyRecord {
    version: u32,
    tier: NodeTierPayload,
    geometry: NodeTierPayload,
    recipe: NodeTierPayload,
    pub(crate) proxy: Option<CanopyProduct>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CanopyProduct {
    pub(crate) mesh: ForestCanopyMesh,
    pub(crate) quality: ForestCanopyQuality,
    pub(crate) source_draws: Vec<u32>,
}

impl Record for CanopyRecord {
    const CURRENT_VERSION: u32 = 2;
    const NAME: &'static str = "forest canopy proxy";

    fn version(&self) -> u32 {
        self.version
    }
}

impl CanopyRecord {
    pub(crate) fn new(
        plan: &NodeTierPlan,
        geometry: &ForestGeometry,
        recipe: ResourceFingerprint,
        proxy: Option<CanopyProduct>,
    ) -> Result<Self, WorldError> {
        if let Some(proxy) = &proxy {
            proxy.validate(plan, geometry)?;
        }
        Ok(Self {
            version: Self::CURRENT_VERSION,
            tier: tier_fingerprint(plan)?,
            geometry: geometry.fingerprint().into(),
            recipe: recipe.into(),
            proxy,
        })
    }

    pub(crate) fn reopen(
        self,
        plan: &NodeTierPlan,
        geometry: &ForestGeometry,
        recipe: ResourceFingerprint,
        fingerprint: ResourceFingerprint,
    ) -> Result<Option<ForestCanopyOutcome>, WorldError> {
        if self.geometry != geometry.fingerprint().into()
            || self.recipe != recipe.into()
            || self.tier != tier_fingerprint(plan)?
        {
            return Ok(None);
        }
        let Some(proxy) = self.proxy else {
            return Ok(Some(ForestCanopyOutcome::Declined));
        };
        proxy.validate(plan, geometry)?;
        Ok(Some(ForestCanopyOutcome::Ready(ForestCanopyProxy {
            mesh: proxy.mesh,
            quality: proxy.quality,
            source_draws: proxy.source_draws,
            node: plan.node(),
            request: plan.request(),
            tier: self.tier,
            fingerprint,
            recipe_fingerprint: recipe,
        })))
    }
}

impl CanopyProduct {
    fn validate(&self, plan: &NodeTierPlan, geometry: &ForestGeometry) -> Result<(), WorldError> {
        if !valid_mesh(plan.node(), &self.mesh, &self.quality)
            || !self.source_draws.is_sorted_by(|a, b| a < b)
        {
            return Err(invalid("invalid forest canopy proxy mesh or quality"));
        }
        let mut source_indices = 0u64;
        for &ordinal in &self.source_draws {
            let draw = plan
                .draws()
                .get(ordinal as usize)
                .filter(|draw| canopy_draw(draw, geometry))
                .ok_or_else(|| invalid("canopy proxy does not own an effective rigid draw"))?;
            let rows = draw
                .runs
                .iter()
                .map(|run| run.rows.len() as u64)
                .sum::<u64>();
            source_indices =
                source_indices.saturating_add(rows * u64::from(draw.binding.indices.get()));
        }
        if u64::from(self.mesh.indices) >= source_indices {
            return Err(invalid("canopy proxy does not reduce source geometry"));
        }
        Ok(())
    }
}

fn valid_mesh(node: HlodNode, mesh: &ForestCanopyMesh, quality: &ForestCanopyQuality) -> bool {
    let [x, z] = node.xz();
    let scale = f64::from(node.level().width_meters());
    let [min_elevation, max_elevation] = quality.light_elevation_degrees;
    mesh.origin.into_iter().all(f32::is_finite)
        && mesh.origin[0] == (x as f64 * scale) as f32
        && mesh.origin[2] == (z as f64 * scale) as f32
        && (0..3).all(|axis| {
            mesh.bounds.min[axis].is_finite()
                && mesh.bounds.max[axis].is_finite()
                && mesh.bounds.min[axis] < mesh.bounds.max[axis]
        })
        && mesh.vertices >= 3
        && mesh.indices > 0
        && mesh.indices.is_multiple_of(3)
        && mesh.body.len == mesh_bytes(mesh.vertices, mesh.indices)
        && quality.directions >= 4
        && quality.sample_spacing_meters.is_finite()
        && quality.sample_spacing_meters > 0.0
        && quality.min_world_units_per_texel.is_finite()
        && quality.min_world_units_per_texel >= quality.sample_spacing_meters
        && (0.0..90.0).contains(&min_elevation)
        && (min_elevation..=90.0).contains(&max_elevation)
        && (0.0..1.0).contains(&quality.worst_missing_coverage)
        && (0.0..1.0).contains(&quality.worst_added_coverage)
}

fn tier_fingerprint(plan: &NodeTierPlan) -> Result<NodeTierPayload, WorldError> {
    let bytes = serde_json::to_vec(plan.record()).map_err(|source| WorldError::Json {
        record: CanopyRecord::NAME,
        source,
    })?;
    Ok(NodeTierPayload {
        len: bytes.len() as u64,
        digest: *blake3::hash(&bytes).as_bytes(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_only_body_requires_matching_bounds_and_valid_indices() {
        let input = ForestCanopyMeshData {
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 1.0]],
            indices: vec![0, 1, 2],
        };
        let (mut bytes, bounds) = input.encode(48).unwrap();
        let mut mesh = ForestCanopyMesh {
            key: "canopy.bin".into(),
            body: NodeTierPayload {
                len: 48,
                digest: [0; 32],
            },
            vertices: 3,
            indices: 3,
            origin: [0.0; 3],
            bounds,
        };
        let decoded = ForestCanopyMeshData::decode(&mesh, &bytes).unwrap();
        assert_eq!(decoded.positions, input.positions);
        assert_eq!(decoded.indices, input.indices);
        mesh.bounds.max[1] = 2.0;
        assert!(ForestCanopyMeshData::decode(&mesh, &bytes).is_err());
        mesh.bounds = bounds;
        bytes[44..].copy_from_slice(&3_u32.to_le_bytes());
        assert!(ForestCanopyMeshData::decode(&mesh, &bytes).is_err());
    }
}
