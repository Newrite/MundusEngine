//! Shared preparation recipe for the two independent inputs to a terrain page.

use serde::{Deserialize, Serialize};

use super::{
    TerrainLayout, TerrainLod, TerrainPage, TerrainTile, Topology, VERTEX_BYTES, tiles::TileGrid,
};
use crate::{CookProduct, Terrain, WorldError, WorldProductCache, invalid};

const GEOMETRY_BYTES: usize = 16;
const PAINT_BYTES: usize = 2;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum TerrainProduct {
    Page { coord: [u32; 2], lod: TerrainLod },
    Tile(TerrainTile),
}

impl TerrainProduct {
    pub fn key(self, space: &str) -> String {
        match self {
            Self::Page { coord, lod } => TerrainLayout::key(space, coord, lod),
            Self::Tile(tile) => TerrainLayout::tile_key(space, tile),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerrainProductProof {
    pub geometry: [u8; 32],
    pub paint: [u8; 32],
    pub vertices: u32,
}

impl TerrainProductProof {
    pub fn geometry_bytes(self) -> u64 {
        u64::from(self.vertices) * GEOMETRY_BYTES as u64
    }

    pub fn paint_bytes(self) -> u64 {
        u64::from(self.vertices) * PAINT_BYTES as u64
    }

    pub fn wire_bytes(self) -> u64 {
        u64::from(self.vertices) * VERTEX_BYTES as u64
    }

    /// Keep the checked terrain wire used by ordinary Wilderness page readers.
    pub fn assemble(self, geometry: &[u8], paint: &[u8]) -> Result<Vec<u8>, WorldError> {
        if geometry.len() as u64 != self.geometry_bytes()
            || paint.len() as u64 != self.paint_bytes()
        {
            return Err(invalid("terrain channel product has the wrong length"));
        }
        let mut bytes = Vec::with_capacity(self.wire_bytes() as usize);
        for (fields, material) in geometry
            .as_chunks::<GEOMETRY_BYTES>()
            .0
            .iter()
            .zip(paint.as_chunks::<PAINT_BYTES>().0)
        {
            bytes.extend_from_slice(fields);
            bytes.extend_from_slice(material);
        }
        Ok(bytes)
    }
}

pub struct TerrainProductPlan<'a> {
    terrain: &'a Terrain,
    layout: &'a TerrainLayout,
    grid: TileGrid,
    topology: Topology,
}

impl TerrainLayout {
    pub fn products(&self) -> impl Iterator<Item = TerrainProduct> + '_ {
        self.pages()
            .flat_map(|coord| {
                [TerrainLod::Coarse, TerrainLod::Fine]
                    .map(|lod| TerrainProduct::Page { coord, lod })
            })
            .chain(self.overview_tiles().map(TerrainProduct::Tile))
    }

    pub fn plan_product<'a>(
        &'a self,
        terrain: &'a Terrain,
        product: TerrainProduct,
    ) -> Result<TerrainProductPlan<'a>, WorldError> {
        self.check_source(terrain)?;
        let (grid, lod) = match product {
            TerrainProduct::Page { coord, lod } => {
                let (start, cells) = self.checked_page(coord)?;
                let grid = TileGrid {
                    start,
                    end: [start[0] + cells[0], start[1] + cells[1]],
                    stride: 1,
                };
                (grid, lod)
            }
            TerrainProduct::Tile(tile) => (self.checked_tile(tile, 0)?, TerrainLod::Coarse),
        };
        let topology = Topology::new(grid.cells(), lod);
        Ok(TerrainProductPlan {
            terrain,
            layout: self,
            grid,
            topology,
        })
    }
}

impl TerrainProductPlan<'_> {
    pub fn build_cached(
        &self,
        proof: TerrainProductProof,
        cache: &mut dyn WorldProductCache,
    ) -> Result<Vec<u8>, WorldError> {
        let geometry = cache.product(
            CookProduct::TerrainGeometry {
                byte_len: proof.geometry_bytes(),
            },
            proof.geometry,
            &mut |_| self.geometry(),
        )?;
        let paint = cache.product(
            CookProduct::TerrainPaint {
                byte_len: proof.paint_bytes(),
            },
            proof.paint,
            &mut |_| self.paint(),
        )?;
        proof.assemble(&geometry, &paint)
    }

    fn coordinates(&self) -> impl Iterator<Item = [u32; 2]> + '_ {
        self.topology.samples().map(|coord| self.grid.sample(coord))
    }

    /// Inclusive canonical sample footprint. Fine/coarse can reject edits
    /// outside this rectangle before hashing the actual sampled inputs.
    pub fn footprint(&self) -> [[u32; 2]; 2] {
        [self.grid.start, self.grid.end]
    }

    pub fn proof(&self) -> Result<TerrainProductProof, WorldError> {
        self.proof_reusing(None, None)
    }

    /// Reuse proofs when the enclosing source partitions were independently
    /// verified unchanged for the corresponding channel.
    pub fn proof_reusing(
        &self,
        geometry: Option<[u8; 32]>,
        paint: Option<[u8; 32]>,
    ) -> Result<TerrainProductProof, WorldError> {
        let geometry = match geometry {
            Some(geometry) => geometry,
            None => {
                let mut hash = blake3::Hasher::new_derive_key("mundus.terrain-product/geometry/v1");
                for coord in self.coordinates() {
                    let source = self
                        .layout
                        .source_vertex(coord, |coord| self.terrain.sample(coord))?;
                    hash.update(&source.sample.height.to_le_bytes());
                    for value in source.heights {
                        hash.update(&value.to_le_bytes());
                    }
                    // Field expansion invalidates an edge where actual normal spans change.
                    for value in source.spans {
                        hash.update(&value.to_le_bytes());
                    }
                }
                *hash.finalize().as_bytes()
            }
        };
        let paint = match paint {
            Some(paint) => paint,
            None => {
                let mut hash = blake3::Hasher::new_derive_key("mundus.terrain-product/paint/v1");
                for coord in self.coordinates() {
                    let sample = self.paint_sample(coord)?;
                    hash.update(&sample.to_le_bytes());
                }
                *hash.finalize().as_bytes()
            }
        };
        Ok(TerrainProductProof {
            geometry,
            paint,
            vertices: u32::try_from(self.topology.vertex_count())
                .expect("one terrain product fits into u32"),
        })
    }

    pub fn geometry(&self) -> Result<Vec<u8>, WorldError> {
        let mut bytes = Vec::with_capacity(self.topology.vertex_count() * GEOMETRY_BYTES);
        for coord in self.coordinates() {
            let source = self
                .layout
                .source_vertex(coord, |coord| self.terrain.sample(coord))?;
            for value in [source.sample.height].into_iter().chain(source.normal()) {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        Ok(bytes)
    }

    pub fn paint(&self) -> Result<Vec<u8>, WorldError> {
        let mut bytes = Vec::with_capacity(self.topology.vertex_count() * PAINT_BYTES);
        for coord in self.coordinates() {
            bytes.extend_from_slice(&self.paint_sample(coord)?.to_le_bytes());
        }
        Ok(bytes)
    }

    fn paint_sample(&self, coord: [u32; 2]) -> Result<u16, WorldError> {
        self.terrain
            .sample(coord)
            .map(|sample| sample.material)
            .ok_or_else(|| invalid(format!("missing terrain paint sample at {coord:?}")))
    }

    pub(crate) fn build_wire(&self) -> Result<TerrainPage, WorldError> {
        self.layout.build_geometry(
            &self.topology,
            |coord| self.grid.sample(coord),
            0,
            |coord| self.terrain.sample(coord),
        )
    }
}
