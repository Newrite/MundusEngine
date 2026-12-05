use super::{
    TERRAIN_PAGE_PREFIX, TerrainGeometrySnapshot, TerrainLayout, TerrainLod, TerrainPage, Topology,
};
use crate::{Terrain, TerrainSample, WorldError, invalid};

/// A node spanning up to 2^level existing terrain pages along each axis.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TerrainTile {
    pub level: u8,
    pub coord: [u32; 2],
}

impl TerrainTile {
    pub const X_MIN: u8 = 1;
    pub const X_MAX: u8 = 2;
    pub const Z_MIN: u8 = 4;
    pub const Z_MAX: u8 = 8;
    const ALL_SIDES: u8 = Self::X_MIN | Self::X_MAX | Self::Z_MIN | Self::Z_MAX;
}

pub(super) struct TileGrid {
    pub(super) start: [u32; 2],
    pub(super) end: [u32; 2],
    pub(super) stride: u32,
}

impl TileGrid {
    pub(super) fn cells(&self) -> [u32; 2] {
        std::array::from_fn(|axis| (self.end[axis] - self.start[axis]).div_ceil(self.stride))
    }

    fn axis_sample(&self, axis: usize, index: u32) -> u32 {
        let sample = u64::from(self.start[axis]) + u64::from(index) * u64::from(self.stride);
        sample.min(u64::from(self.end[axis])) as u32
    }

    pub(super) fn sample(&self, [x, z]: [u32; 2]) -> [u32; 2] {
        [self.axis_sample(0, x), self.axis_sample(1, z)]
    }
}

impl TerrainLayout {
    /// Smallest quadtree node containing the entire page grid.
    pub fn overview_root(&self) -> Option<TerrainTile> {
        let [width, depth] = self.page_counts();
        let last = width.max(depth).checked_sub(1)?;
        Some(TerrainTile {
            level: (u32::BITS - last.leading_zeros()) as u8,
            coord: [0, 0],
        })
    }

    /// Clipped, half-open rectangle in level-zero page coordinates.
    pub fn tile_page_rect(&self, tile: TerrainTile) -> Option<[[u32; 2]; 2]> {
        if tile.level > self.overview_root()?.level {
            return None;
        }
        let span = 1u64 << tile.level;
        let counts = self.page_counts().map(u64::from);
        let start = tile.coord.map(|v| u64::from(v) * span);
        if (0..2).any(|axis| start[axis] >= counts[axis]) {
            return None;
        }
        let end = std::array::from_fn(|axis| (start[axis] + span).min(counts[axis]) as u32);
        Some([start.map(|v| v as u32), end])
    }

    pub fn tile_key(space: &str, tile: TerrainTile) -> String {
        let TerrainTile {
            level,
            coord: [x, z],
        } = tile;
        if level == 0 {
            return Self::key(space, tile.coord, TerrainLod::Coarse);
        }
        format!("{TERRAIN_PAGE_PREFIX}{space}/overview/{level}/{x}-{z}.terrain")
    }

    pub fn tile_byte_len(&self, tile: TerrainTile) -> Option<u64> {
        let grid = self.checked_tile(tile, 0).ok()?;
        Some(Topology::new(grid.cells(), TerrainLod::Coarse).byte_len() as u64)
    }

    /// Produce canonical vertex bytes and locally stitched indices for a far node (level >= 1).
    pub fn build_tile(
        &self,
        terrain: &Terrain,
        tile: TerrainTile,
        stitch_mask: u8,
    ) -> Result<TerrainPage, WorldError> {
        self.check_source(terrain)?;
        let grid = self.checked_tile(tile, stitch_mask)?;
        self.build_geometry(
            &Topology::new(grid.cells(), TerrainLod::Coarse),
            |coord| grid.sample(coord),
            stitch_mask,
            |coord| terrain.sample(coord),
        )
    }

    pub fn decode_tile(
        &self,
        tile: TerrainTile,
        stitch_mask: u8,
        bytes: &[u8],
    ) -> Result<TerrainPage, WorldError> {
        let grid = self.checked_tile(tile, stitch_mask)?;
        self.decode_geometry(
            &Topology::new(grid.cells(), TerrainLod::Coarse),
            |coord| grid.sample(coord),
            stitch_mask,
            bytes,
        )
    }

    pub fn tile_source_hash(
        &self,
        terrain: &Terrain,
        tile: TerrainTile,
    ) -> Result<[u8; 32], WorldError> {
        self.check_source(terrain)?;
        let grid = self.checked_tile(tile, 0)?;
        let topology = Topology::new(grid.cells(), TerrainLod::Coarse);
        self.hash_samples(
            self.tile_hasher(tile),
            terrain,
            topology.samples().map(|coord| grid.sample(coord)),
        )
    }

    /// Capture a level-one or coarser tile from the retained source samples and their normals' inputs.
    /// All stitch masks share this snapshot and its source digest.
    pub fn capture_tile(
        &self,
        tile: TerrainTile,
        sample: impl FnMut([u32; 2]) -> Option<TerrainSample>,
    ) -> Result<TerrainGeometrySnapshot, WorldError> {
        let grid = self.checked_tile(tile, 0)?;
        self.capture_geometry(
            Topology::new(grid.cells(), TerrainLod::Coarse),
            |coord| grid.sample(coord),
            self.tile_hasher(tile),
            TerrainTile::ALL_SIDES,
            sample,
        )
    }

    fn tile_hasher(&self, tile: TerrainTile) -> blake3::Hasher {
        let mut hash = blake3::Hasher::new();
        hash.update(b"mundus.terrain-tile/v1\0")
            .update(&[tile.level]);
        self.hash_layout_and_address(&mut hash, tile.coord);
        hash
    }

    pub(super) fn checked_tile(
        &self,
        tile: TerrainTile,
        stitch_mask: u8,
    ) -> Result<TileGrid, WorldError> {
        self.validate()?;
        if tile.level == 0 || stitch_mask & !TerrainTile::ALL_SIDES != 0 {
            return Err(invalid(format!(
                "invalid overview tile level or stitch mask for {tile:?}"
            )));
        }
        let [start, end] = self
            .tile_page_rect(tile)
            .ok_or_else(|| invalid(format!("overview tile {tile:?} is outside the layout")))?;
        let grid = TileGrid {
            start: start.map(|page| page * Self::PAGE_CELLS),
            end: std::array::from_fn(|axis| {
                (u64::from(end[axis]) * u64::from(Self::PAGE_CELLS))
                    .min(u64::from(self.dimensions[axis] - 1)) as u32
            }),
            stride: 1 << (tile.level - 1),
        };
        for (axis, count) in grid.cells().into_iter().enumerate() {
            let mut previous = self.axis_position(axis, grid.start[axis]);
            for index in 1..=count {
                let next = self.axis_position(axis, grid.axis_sample(axis, index));
                if !next.is_finite() || next <= previous {
                    return Err(invalid(format!(
                        "overview tile {tile:?} has unrepresentable grid coordinates"
                    )));
                }
                previous = next;
            }
        }
        Ok(grid)
    }
}
