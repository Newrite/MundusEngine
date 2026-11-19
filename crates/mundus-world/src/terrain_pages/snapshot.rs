use super::{SourceVertex, TerrainLayout, TerrainLod, TerrainPage, Topology};
use crate::{TerrainSample, WorldError, invalid};

/// Immutable inputs for one addressed geometry product and its V6 dependency digest.
/// The snapshot owns the retained center samples and their four source-grid normal heights.
/// Capture makes at most five reader calls per retained vertex, including clamped edges.
pub struct TerrainGeometrySnapshot {
    layout: TerrainLayout,
    topology: Topology,
    vertices: Vec<([u32; 2], SourceVertex)>,
    allowed_stitch_mask: u8,
    source_hash: [u8; 32],
}

impl TerrainGeometrySnapshot {
    /// Same identity used by the V6 cooker's cache for this page LOD or overview tile.
    pub fn source_hash(&self) -> [u8; 32] {
        self.source_hash
    }

    /// Build geometry without accessing the source again. Base pages use mask zero.
    pub fn build(&self, stitch_mask: u8) -> Result<TerrainPage, WorldError> {
        if stitch_mask & !self.allowed_stitch_mask != 0 {
            return Err(invalid(format!(
                "invalid stitch mask {stitch_mask} for captured terrain"
            )));
        }
        Ok(TerrainPage {
            vertices: self
                .vertices
                .iter()
                .map(|(coord, vertex)| vertex.to_vertex(self.layout.xz(*coord)))
                .collect(),
            indices: self.topology.indices(stitch_mask),
        })
    }
}

impl TerrainLayout {
    /// Capture one base page LOD, including the coarse surface used by a level-zero fallback.
    /// A caller can share a memoizing sample reader across several captures in one edit batch.
    pub fn capture_page(
        &self,
        coord: [u32; 2],
        lod: TerrainLod,
        sample: impl FnMut([u32; 2]) -> Option<TerrainSample>,
    ) -> Result<TerrainGeometrySnapshot, WorldError> {
        let (start, cells) = self.checked_page(coord)?;
        self.capture_geometry(
            Topology::new(cells, lod),
            |[x, z]| [start[0] + x, start[1] + z],
            self.page_hasher(coord, lod),
            0,
            sample,
        )
    }

    pub(super) fn capture_geometry(
        &self,
        topology: Topology,
        coordinate: impl Fn([u32; 2]) -> [u32; 2],
        mut hash: blake3::Hasher,
        allowed_stitch_mask: u8,
        mut sample: impl FnMut([u32; 2]) -> Option<TerrainSample>,
    ) -> Result<TerrainGeometrySnapshot, WorldError> {
        let mut vertices = Vec::with_capacity(topology.vertex_count());
        for coord in topology.samples().map(coordinate) {
            let vertex = self.source_vertex(coord, &mut sample)?;
            vertex.hash_into(&mut hash);
            vertices.push((coord, vertex));
        }
        Ok(TerrainGeometrySnapshot {
            layout: *self,
            topology,
            vertices,
            allowed_stitch_mask,
            source_hash: *hash.finalize().as_bytes(),
        })
    }
}
