use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    Space, Terrain, TerrainSample, TerrainSampleChange, TerrainSurface, WorldError, invalid,
    terrain::{grid_axis_position, sample_surface, surface_axis},
};

mod overview;
mod products;
mod snapshot;
mod tiles;
mod topology;

pub use products::{TerrainProduct, TerrainProductPlan, TerrainProductProof};
pub use snapshot::TerrainGeometrySnapshot;
pub use tiles::TerrainTile;

#[cfg(test)]
mod tests;

use topology::Topology;

pub(crate) const TERRAIN_PAGE_PREFIX: &str = "terrain/";
const VERTEX_BYTES: usize = 18;

/// Addressing for a canonical terrain sample grid shared by all LODs.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerrainLayout {
    pub origin: [f32; 2],
    pub spacing: f32,
    pub dimensions: [u32; 2],
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum TerrainLod {
    Coarse,
    Fine,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TerrainPage {
    pub vertices: Vec<TerrainVertex>,
    pub indices: Vec<u32>,
}

/// Owned samples of a single page and its normal halo.
#[derive(Debug)]
pub struct TerrainPageSnapshot {
    layout: TerrainLayout,
    start: [u32; 2],
    cells: [u32; 2],
    sample_start: [u32; 2],
    sample_width: usize,
    samples: Vec<TerrainSample>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainVertex {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub material: u16,
}

impl From<&Terrain> for TerrainLayout {
    fn from(terrain: &Terrain) -> Self {
        Self {
            origin: terrain.origin,
            spacing: terrain.spacing,
            dimensions: terrain.dimensions,
        }
    }
}

impl TerrainLod {
    fn label(self) -> &'static str {
        match self {
            Self::Coarse => "coarse",
            Self::Fine => "fine",
        }
    }
}

impl TerrainLayout {
    pub const PAGE_CELLS: u32 = 16;

    pub fn page_counts(&self) -> [u32; 2] {
        if self.dimensions.into_iter().any(|count| count < 2) {
            return [0; 2];
        }
        self.dimensions
            .map(|count| (count - 1).div_ceil(Self::PAGE_CELLS))
    }

    pub fn pages(&self) -> impl Iterator<Item = [u32; 2]> {
        let [columns, rows] = self.page_counts();
        (0..rows).flat_map(move |row| (0..columns).map(move |column| [column, row]))
    }

    /// Global start sample and cell count on each axis.
    pub fn page_cells(&self, coord: [u32; 2]) -> Option<([u32; 2], [u32; 2])> {
        let [columns, rows] = self.page_counts();
        if coord[0] >= columns || coord[1] >= rows {
            return None;
        }
        let start = coord.map(|coord| coord * Self::PAGE_CELLS);
        let cells = std::array::from_fn(|axis| {
            (self.dimensions[axis] - 1 - start[axis]).min(Self::PAGE_CELLS)
        });
        Some((start, cells))
    }

    pub fn page_bounds(&self, coord: [u32; 2]) -> Option<[[f32; 2]; 2]> {
        let (start, cells) = self.checked_page(coord).ok()?;
        let end = std::array::from_fn(|axis| start[axis] + cells[axis]);
        Some([self.xz(start), self.xz(end)])
    }

    pub fn key(space: &str, [x, z]: [u32; 2], lod: TerrainLod) -> String {
        format!(
            "{TERRAIN_PAGE_PREFIX}{space}/{x}-{z}-{}.terrain",
            lod.label()
        )
    }

    pub fn byte_len(&self, coord: [u32; 2], lod: TerrainLod) -> Option<u64> {
        self.validate().ok()?;
        let (_, cells) = self.page_cells(coord)?;
        Some(Topology::new(cells, lod).byte_len() as u64)
    }

    pub fn build_page(
        &self,
        terrain: &Terrain,
        coord: [u32; 2],
        lod: TerrainLod,
    ) -> Result<TerrainPage, WorldError> {
        let (start, cells) = self.checked_source_page(terrain, coord)?;
        self.tessellate(start, cells, lod, |coordinate| terrain.sample(coordinate))
    }

    /// Copy the page and at most one sample beyond each edge for vertex normals.
    pub fn snapshot_page(
        &self,
        terrain: &Terrain,
        coord: [u32; 2],
    ) -> Result<TerrainPageSnapshot, WorldError> {
        let (start, cells) = self.checked_source_page(terrain, coord)?;
        let sample_start = start.map(|index| index.saturating_sub(1));
        let [end_x, end_z] = std::array::from_fn(|axis| {
            (start[axis] + cells[axis] + 1).min(self.dimensions[axis] - 1)
        });
        let sample_width = (end_x - sample_start[0] + 1) as usize;
        let rows = sample_start[1]..=end_z;
        let mut samples = Vec::with_capacity(sample_width * (end_z - sample_start[1] + 1) as usize);
        for row in rows {
            let index = terrain
                .sample_index([sample_start[0], row])
                .expect("snapshot row starts inside terrain");
            samples.extend_from_slice(&terrain.samples[index..index + sample_width]);
        }
        Ok(TerrainPageSnapshot {
            layout: *self,
            start,
            cells,
            sample_start,
            sample_width,
            samples,
        })
    }

    fn tessellate(
        &self,
        start: [u32; 2],
        cells: [u32; 2],
        lod: TerrainLod,
        sample: impl Fn([u32; 2]) -> Option<TerrainSample>,
    ) -> Result<TerrainPage, WorldError> {
        self.build_geometry(
            &Topology::new(cells, lod),
            |[x, z]| [start[0] + x, start[1] + z],
            0,
            sample,
        )
    }

    fn build_geometry(
        &self,
        topology: &Topology,
        coordinate: impl Fn([u32; 2]) -> [u32; 2],
        stitch_mask: u8,
        sample: impl Fn([u32; 2]) -> Option<TerrainSample>,
    ) -> Result<TerrainPage, WorldError> {
        let mut vertices = Vec::with_capacity(topology.vertex_count());
        for coordinate in topology.samples().map(coordinate) {
            let source = self.source_vertex(coordinate, &sample)?;
            vertices.push(source.to_vertex(self.xz(coordinate)));
        }
        Ok(TerrainPage {
            vertices,
            indices: topology.indices(stitch_mask),
        })
    }

    /// Cache identity of the retained heights/materials and the heights used by their normals.
    pub fn source_hash(
        &self,
        terrain: &Terrain,
        coord: [u32; 2],
        lod: TerrainLod,
    ) -> Result<[u8; 32], WorldError> {
        let (start, cells) = self.checked_source_page(terrain, coord)?;
        let topology = Topology::new(cells, lod);
        self.hash_samples(
            self.page_hasher(coord, lod),
            terrain,
            topology
                .samples()
                .map(|[x, z]| [start[0] + x, start[1] + z]),
        )
    }

    fn page_hasher(&self, coord: [u32; 2], lod: TerrainLod) -> blake3::Hasher {
        let mut hash = blake3::Hasher::new();
        hash.update(b"mundus.terrain-page/v1\0")
            .update(lod.label().as_bytes());
        self.hash_layout_and_address(&mut hash, coord);
        hash
    }

    fn hash_layout_and_address(&self, hash: &mut blake3::Hasher, coord: [u32; 2]) {
        for value in self.origin.into_iter().chain([self.spacing]) {
            hash.update(&value.to_le_bytes());
        }
        for value in self.dimensions.into_iter().chain(coord) {
            hash.update(&value.to_le_bytes());
        }
    }

    fn hash_samples(
        &self,
        mut hash: blake3::Hasher,
        terrain: &Terrain,
        coordinates: impl Iterator<Item = [u32; 2]>,
    ) -> Result<[u8; 32], WorldError> {
        for coordinate in coordinates {
            let source = self.source_vertex(coordinate, |coordinate| terrain.sample(coordinate))?;
            source.hash_into(&mut hash);
        }
        Ok(*hash.finalize().as_bytes())
    }

    pub fn decode_page(
        &self,
        coord: [u32; 2],
        lod: TerrainLod,
        bytes: &[u8],
    ) -> Result<TerrainPage, WorldError> {
        let (start, cells) = self.checked_page(coord)?;
        self.decode_geometry(
            &Topology::new(cells, lod),
            |[x, z]| [start[0] + x, start[1] + z],
            0,
            bytes,
        )
    }

    fn decode_geometry(
        &self,
        topology: &Topology,
        coordinate: impl Fn([u32; 2]) -> [u32; 2],
        stitch_mask: u8,
        bytes: &[u8],
    ) -> Result<TerrainPage, WorldError> {
        let expected = topology.byte_len();
        if bytes.len() != expected {
            return Err(invalid(format!(
                "terrain geometry has {} bytes, expected {expected}",
                bytes.len()
            )));
        }

        let mut vertices = Vec::with_capacity(topology.vertex_count());
        for (sample, encoded) in topology.samples().zip(bytes.as_chunks::<VERTEX_BYTES>().0) {
            vertices.push(TerrainVertex::decode(self.xz(coordinate(sample)), encoded)?);
        }
        Ok(TerrainPage {
            vertices,
            indices: topology.indices(stitch_mask),
        })
    }

    /// Sample a fine page whose vertices are in canonical row-major order.
    pub fn fine_surface_at(
        &self,
        coord: [u32; 2],
        page: &TerrainPage,
        [x, z]: [f32; 2],
    ) -> Option<TerrainSurface> {
        let (start, [width, depth]) = self.page_cells(coord)?;
        if page.vertices.len() != ((width + 1) * (depth + 1)) as usize {
            return None;
        }
        let (column, u) = surface_axis(start[0], start[0] + width, x, |index| {
            self.axis_position(0, index)
        })?;
        let (row, v) = surface_axis(start[1], start[1] + depth, z, |index| {
            self.axis_position(1, index)
        })?;
        sample_surface([column, row], [u, v], |[x, z]| {
            let index = (z - start[1]) * (width + 1) + x - start[0];
            let vertex = page.vertices.get(index as usize)?;
            let [px, height, pz] = vertex.position;
            ([px, pz] == self.xz([x, z]) && height.is_finite()).then_some(TerrainSample {
                height,
                material: vertex.material,
            })
        })
    }

    // Check the layout envelope here. Interior coordinates are checked when addressing a page.
    pub(crate) fn validate(&self) -> Result<(), WorldError> {
        if self.dimensions.into_iter().any(|count| count < 2)
            || !(self.spacing.is_finite() && self.spacing > 0.0)
            || !self.origin.into_iter().all(f32::is_finite)
        {
            return Err(invalid("invalid terrain layout"));
        }
        for (axis, count) in self.dimensions.into_iter().enumerate() {
            let end = self.axis_position(axis, count - 1);
            if !end.is_finite()
                || self.axis_position(axis, 1) <= self.origin[axis]
                || end <= self.axis_position(axis, count - 2)
            {
                return Err(invalid("terrain grid coordinates cannot be represented"));
            }
        }
        Ok(())
    }

    pub(crate) fn check_bounds(&self, space: &Space) -> Result<(), WorldError> {
        self.validate()?;
        let [x, z] = self.origin;
        let [max_x, max_z] = self.xz(self.dimensions.map(|count| count - 1));
        let bounds = &space.bounds;
        if x < bounds.min[0] || z < bounds.min[2] || max_x > bounds.max[0] || max_z > bounds.max[2]
        {
            return Err(invalid(format!(
                "terrain extends outside space {}",
                space.id
            )));
        }
        Ok(())
    }

    fn xz(&self, [x, z]: [u32; 2]) -> [f32; 2] {
        [self.axis_position(0, x), self.axis_position(1, z)]
    }

    fn axis_position(&self, axis: usize, index: u32) -> f32 {
        grid_axis_position(self.origin[axis], self.spacing, index)
    }

    fn checked_page(&self, coord: [u32; 2]) -> Result<([u32; 2], [u32; 2]), WorldError> {
        self.validate()?;
        let (start, cells) = self
            .page_cells(coord)
            .ok_or_else(|| invalid(format!("terrain page {coord:?} is outside the layout")))?;
        for axis in 0..2 {
            let first = start[axis];
            let mut previous = self.axis_position(axis, first);
            for index in first + 1..=first + cells[axis] {
                let position = self.axis_position(axis, index);
                if !position.is_finite() || position <= previous {
                    return Err(invalid(format!(
                        "terrain page {coord:?} has unrepresentable grid coordinates"
                    )));
                }
                previous = position;
            }
        }
        Ok((start, cells))
    }

    fn checked_source_page(
        &self,
        terrain: &Terrain,
        coord: [u32; 2],
    ) -> Result<([u32; 2], [u32; 2]), WorldError> {
        self.check_source(terrain)?;
        self.checked_page(coord)
    }

    fn check_source(&self, terrain: &Terrain) -> Result<(), WorldError> {
        let [width, depth] = self.dimensions;
        let sample_count = usize::try_from(u64::from(width) * u64::from(depth));
        if *self != Self::from(terrain) || sample_count != Ok(terrain.samples.len()) {
            return Err(invalid("terrain source does not match page layout"));
        }
        Ok(())
    }

    fn normal_coordinates(&self, [x, z]: [u32; 2]) -> [[u32; 2]; 4] {
        let [width, depth] = self.dimensions;
        [
            [x.saturating_sub(1), z],
            [(x + 1).min(width - 1), z],
            [x, z.saturating_sub(1)],
            [x, (z + 1).min(depth - 1)],
        ]
    }

    fn source_vertex(
        &self,
        coord: [u32; 2],
        mut sample: impl FnMut([u32; 2]) -> Option<TerrainSample>,
    ) -> Result<SourceVertex, WorldError> {
        let mut checked_sample = |coord| {
            sample(coord)
                .filter(|sample| sample.height.is_finite())
                .ok_or_else(|| invalid(format!("invalid terrain sample at {coord:?}")))
        };
        let [west, east, north, south] = self.normal_coordinates(coord);
        let span = |axis, first, last| {
            f64::from(self.axis_position(axis, last)) - f64::from(self.axis_position(axis, first))
        };
        let spans = [span(0, west[0], east[0]), span(1, north[1], south[1])];
        if !spans.into_iter().all(|span| span.is_finite() && span > 0.0) {
            return Err(invalid(
                "terrain normal uses unrepresentable grid coordinates",
            ));
        }
        Ok(SourceVertex {
            sample: checked_sample(coord)?,
            heights: [
                checked_sample(west)?.height,
                checked_sample(east)?.height,
                checked_sample(north)?.height,
                checked_sample(south)?.height,
            ],
            spans,
        })
    }

    pub(crate) fn affected_pages(
        terrain: &Terrain,
        changes: &[TerrainSampleChange],
    ) -> BTreeSet<[u32; 2]> {
        let layout = Self::from(terrain);
        let [columns, rows] = layout.page_counts();
        let mut pages = BTreeSet::new();
        let mut include_sample = |[x, z]: [u32; 2]| {
            // A sample on a page edge is a vertex of both adjacent pages.
            let range = |sample: u32, count: u32| {
                sample.saturating_sub(1) / Self::PAGE_CELLS
                    ..=(sample / Self::PAGE_CELLS).min(count - 1)
            };
            for row in range(z, rows) {
                for column in range(x, columns) {
                    pages.insert([column, row]);
                }
            }
        };
        for change in changes {
            let coord = change.coordinate;
            include_sample(coord);
            if change.before.height.to_bits() != change.after.height.to_bits() {
                // The centered normal stencil also makes these vertices depend on this height.
                for neighbor in layout.normal_coordinates(coord) {
                    include_sample(neighbor);
                }
            }
        }
        pages
    }
}

impl TerrainPageSnapshot {
    pub fn build(&self, lod: TerrainLod) -> Result<TerrainPage, WorldError> {
        self.layout
            .tessellate(self.start, self.cells, lod, |[x, z]| {
                let column = x.checked_sub(self.sample_start[0])? as usize;
                let row = z.checked_sub(self.sample_start[1])? as usize;
                if column >= self.sample_width {
                    return None;
                }
                self.samples.get(row * self.sample_width + column).copied()
            })
    }
}

impl TerrainPage {
    /// Encode heights, normals and materials in topology order. XZ and indices are implicit.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.vertices.len() * VERTEX_BYTES);
        for vertex in &self.vertices {
            for value in [vertex.position[1]].into_iter().chain(vertex.normal) {
                bytes.extend(value.to_le_bytes());
            }
            bytes.extend(vertex.material.to_le_bytes());
        }
        bytes
    }
}

impl TerrainVertex {
    fn decode([x, z]: [f32; 2], encoded: &[u8; VERTEX_BYTES]) -> Result<Self, WorldError> {
        let (fields, material) = encoded.as_chunks::<4>();
        let [height, nx, ny, nz] = std::array::from_fn(|index| f32::from_le_bytes(fields[index]));
        let normal = [nx, ny, nz];
        let length_squared: f32 = normal.into_iter().map(|value| value * value).sum();
        if !height.is_finite() || !(0.9999..=1.0001).contains(&length_squared) || ny < 0.0 {
            return Err(invalid(
                "terrain vertex has an invalid height or unit normal",
            ));
        }
        Ok(Self {
            position: [x, height, z],
            normal,
            material: u16::from_le_bytes([material[0], material[1]]),
        })
    }
}

struct SourceVertex {
    sample: TerrainSample,
    heights: [f32; 4],
    spans: [f64; 2],
}

impl SourceVertex {
    fn to_vertex(&self, [x, z]: [f32; 2]) -> TerrainVertex {
        TerrainVertex {
            position: [x, self.sample.height, z],
            normal: self.normal(),
            material: self.sample.material,
        }
    }

    fn hash_into(&self, hash: &mut blake3::Hasher) {
        hash.update(&self.sample.material.to_le_bytes());
        for height in [self.sample.height].into_iter().chain(self.heights) {
            hash.update(&height.to_le_bytes());
        }
    }

    fn normal(&self) -> [f32; 3] {
        let [west, east, north, south] = self.heights.map(f64::from);
        let dx = (east - west) / self.spans[0];
        let dz = (south - north) / self.spans[1];
        let inverse_length = 1.0 / (dx * dx + dz * dz + 1.0).sqrt();
        [-dx * inverse_length, inverse_length, -dz * inverse_length].map(|value| value as f32)
    }
}
