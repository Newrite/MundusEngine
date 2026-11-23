//! Derived fixed-sun tiles in an independent VFS namespace.
//!
//! One catalog names sparse, tightly packed D32 layers. A missing tile carries
//! no coverage proof. A verified body must still match the viewer's current
//! caster coverage and tile reservation before it can replace a stock draw.

use glam::DVec3;
use mundus_vfs::Vfs;
use serde::{Deserialize, Serialize};

use crate::{
    Record, WORLD_INDEX_KEY, WorldError, decode, encode, invalid, resource_io, validate_id,
};

pub const PREFIX: &str = "shadow-atlas/";
pub const FORMAT_VERSION: u32 = 1;
pub const PRODUCER_VERSION: u32 = 1;

/// Stamp only the original immutable world mounts, including placement and
/// asset resources. Mount the atlas separately when resolving derived keys.
pub fn packed_input_stamp(original: &Vfs) -> Result<[u8; 32], WorldError> {
    if !original.is_packed_snapshot() {
        return Err(invalid(
            "shadow atlas requires immutable packed world inputs",
        ));
    }
    original
        .resource_len(WORLD_INDEX_KEY)
        .map_err(|e| resource_io(WORLD_INDEX_KEY, e))?;
    let stamp = original
        .packed_input_digest(PREFIX)
        .ok_or_else(|| invalid("shadow atlas requires a packed world input digest"))?;
    // No portable VFS key starts with NUL. Catch sources which would otherwise
    // omit an authoritative resource from the claimed world digest.
    if original.packed_input_digest("\0") != Some(stamp) {
        return Err(invalid(
            "original world mounts occupy the shadow atlas namespace",
        ));
    }
    Ok(stamp)
}

/// The selected source, native raster, and sampling policy. Compare all fields
/// to a value independently assembled from the active world and renderer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AtlasIdentity {
    pub packed_input: [u8; 32],
    pub world: String,
    pub space: String,
    /// Effective extracted direction, from the sun toward the scene.
    pub raster_sun_bits: [u32; 3],
    pub policy: RasterPolicy,
    pub grid: AtlasGrid,
    pub depth_format: DepthFormat,
    pub depth_convention: DepthConvention,
    pub producer_version: u32,
}

/// Each digest is supplied by the producer from the named current inputs.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RasterPolicy {
    /// Caster membership rules, variants, effective tiers and LOD policy.
    pub caster_lod: [u8; 32],
    /// Alpha material and texture rules, including sampler and mip selection.
    pub alpha_sampling: [u8; 32],
    /// Effective shadow configuration and raster/receiver policy, including bias and PCF.
    pub raster_and_receiver: [u8; 32],
}

/// World-origin light-space grid. The third basis row points toward the sun.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AtlasGrid {
    pub basis_bits: [[u64; 3]; 3],
    pub texel_meters_bits: u64,
    pub core_texels: u32,
    pub apron_texels: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DepthFormat {
    /// Row-major IEEE-754 f32 words in little-endian order, without row padding.
    D32FloatLe,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DepthConvention {
    /// WebGPU [0, 1] clip depth, zero clear, increasing depth toward the sun.
    ReverseZ,
}

/// Coordinates are sorted by signed row (Y), then signed column (X).
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TileCoord {
    pub y: i32,
    pub x: i32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TileEntry {
    pub coord: TileCoord,
    pub light_depth_bits: [u64; 2],
    /// Column-major f32 clip-from-world matrix as written by the depth producer.
    pub clip_from_world_bits: [u32; 16],
    pub body_bytes: u64,
    pub body_blake3: [u8; 32],
}

/// Per-catalog I/O and metadata admission supplied by the caller.
#[derive(Clone, Copy, Debug)]
pub struct CatalogGrant {
    pub bytes: u64,
    pub tiles: usize,
}

#[derive(Debug)]
pub struct ShadowAtlas {
    catalog: Catalog,
    prefix: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u32,
    identity: AtlasIdentity,
    tiles: Vec<TileEntry>,
}

impl Record for Catalog {
    const NAME: &'static str = "fixed-sun shadow atlas";
    const CURRENT_VERSION: u32 = FORMAT_VERSION;

    fn version(&self) -> u32 {
        self.version
    }
}

impl AtlasIdentity {
    fn prefix(&self) -> Result<String, WorldError> {
        self.validate()?;
        let canonical = serde_json::to_vec(self).map_err(|source| WorldError::Json {
            record: "fixed-sun shadow atlas identity",
            source,
        })?;
        let mut hash = blake3::Hasher::new_derive_key("mundus.shadow-atlas/catalog/v1");
        hash.update(&canonical);
        Ok(format!("{PREFIX}{}", hash.finalize().to_hex()))
    }

    pub fn catalog_key(&self) -> Result<String, WorldError> {
        Ok(catalog_key(&self.prefix()?))
    }

    pub fn tile_key(&self, coord: TileCoord) -> Result<String, WorldError> {
        Ok(tile_key(&self.prefix()?, coord))
    }

    /// Generate metadata for an exact, completed layer after native readback.
    pub fn tile_entry(
        &self,
        coord: TileCoord,
        depth: [f64; 2],
        clip_from_world: [f32; 16],
        d32_le: &[u8],
    ) -> Result<TileEntry, WorldError> {
        self.validate()?;
        let body_bytes = self.grid.body_bytes()?;
        let mut entry = TileEntry {
            coord,
            light_depth_bits: depth.map(f64::to_bits),
            clip_from_world_bits: clip_from_world.map(f32::to_bits),
            body_bytes,
            body_blake3: [0; 32],
        };
        entry.validate(self.grid, body_bytes)?;
        entry.body_blake3 = d32_digest(d32_le, body_bytes)?;
        Ok(entry)
    }

    fn validate(&self) -> Result<(), WorldError> {
        validate_id(&self.world)?;
        validate_id(&self.space)?;
        self.validate_producer()?;
        let rays = DVec3::from_array(self.raster_sun_bits.map(|v| f64::from(f32::from_bits(v))));
        let [x, y, z] = self.grid.basis().map(DVec3::from_array);
        let epsilon = 64. * f64::EPSILON;
        let Some(toward_sun) = (-rays).try_normalize() else {
            return Err(invalid("invalid effective shadow atlas sun direction"));
        };
        if [x, y, z]
            .into_iter()
            .any(|axis| !axis.is_finite() || (axis.length_squared() - 1.).abs() > epsilon)
            || x.dot(y).abs() > epsilon
            || (x.cross(y) - z).abs().max_element() > epsilon
            || (z - toward_sun).abs().max_element() > epsilon
        {
            return Err(invalid("invalid fixed-sun shadow atlas basis"));
        }
        self.grid.body_bytes()?;
        Ok(())
    }

    fn validate_producer(&self) -> Result<(), WorldError> {
        if self.producer_version != PRODUCER_VERSION {
            return Err(WorldError::Version {
                record: "fixed-sun shadow atlas producer",
                found: self.producer_version,
                expected: PRODUCER_VERSION,
            });
        }
        Ok(())
    }
}

impl AtlasGrid {
    fn basis(self) -> [[f64; 3]; 3] {
        self.basis_bits.map(|axis| axis.map(f64::from_bits))
    }

    pub fn layer_side(self) -> Result<u32, WorldError> {
        self.apron_texels
            .checked_mul(2)
            .and_then(|apron| self.core_texels.checked_add(apron))
            .filter(|_| self.core_texels != 0)
            .ok_or_else(|| invalid("invalid shadow atlas core/apron extent"))
    }

    fn tile_meters(self) -> Option<f64> {
        let meters = f64::from_bits(self.texel_meters_bits) * f64::from(self.core_texels);
        (meters.is_finite() && meters > 0.).then_some(meters)
    }

    pub fn body_bytes(self) -> Result<u64, WorldError> {
        let side = u64::from(self.layer_side()?);
        self.tile_meters()
            .and_then(|_| side.checked_mul(side))
            .and_then(|texels| texels.checked_mul(4))
            .ok_or_else(|| invalid("invalid shadow atlas pitch or layer byte length"))
    }

    // Keep this native format's world-origin projection in the same operation
    // order as the raster grid so f32 matrix words compare bit-for-bit.
    fn projection(self, coord: TileCoord, [low, high]: [f64; 2]) -> Option<[u32; 16]> {
        let [x, y, z] = self.basis();
        let tile = self.tile_meters()?;
        let apron = f64::from(self.apron_texels) * (tile / f64::from(self.core_texels));
        let xy = 2. / (tile + 2. * apron);
        let width = high - low;
        let depth = 1. / width;
        if !width.is_finite() || width <= 0. || !depth.is_finite() || xy <= 0. {
            return None;
        }
        let center_x = (f64::from(coord.x) + 0.5) * tile;
        let center_y = (f64::from(coord.y) + 0.5) * tile;
        let matrix = [
            x[0] * xy,
            y[0] * xy,
            z[0] * depth,
            0.,
            x[1] * xy,
            y[1] * xy,
            z[1] * depth,
            0.,
            x[2] * xy,
            y[2] * xy,
            z[2] * depth,
            0.,
            -center_x * xy,
            -center_y * xy,
            -low * depth,
            1.,
        ]
        .map(|entry| entry as f32);
        (matrix.into_iter().all(f32::is_finite)
            && (0..3).all(|row| (0..3).any(|col| matrix[4 * col + row] != 0.)))
        .then(|| matrix.map(f32::to_bits))
    }
}

impl TileEntry {
    /// Compare the matrix and light-depth range of a current renderer reservation.
    pub fn matches_projection(&self, depth: [f64; 2], clip_from_world: [f32; 16]) -> bool {
        self.light_depth_bits == depth.map(f64::to_bits)
            && self.clip_from_world_bits == clip_from_world.map(f32::to_bits)
    }

    fn validate(&self, grid: AtlasGrid, body_bytes: u64) -> Result<(), WorldError> {
        if self.body_bytes != body_bytes
            || grid.projection(self.coord, self.light_depth_bits.map(f64::from_bits))
                != Some(self.clip_from_world_bits)
        {
            return Err(invalid(format!(
                "invalid shadow atlas tile projection or length at ({}, {})",
                self.coord.x, self.coord.y
            )));
        }
        Ok(())
    }
}

impl ShadowAtlas {
    pub fn new(
        identity: AtlasIdentity,
        tiles: Vec<TileEntry>,
        max_tiles: usize,
    ) -> Result<Self, WorldError> {
        Self::validate(
            Catalog {
                version: FORMAT_VERSION,
                identity,
                tiles,
            },
            max_tiles,
        )
    }

    pub fn from_bytes(
        bytes: &[u8],
        expected: &AtlasIdentity,
        grant: CatalogGrant,
    ) -> Result<Self, WorldError> {
        if bytes.len() as u64 > grant.bytes {
            return Err(invalid("shadow atlas catalog exceeds its byte grant"));
        }
        let catalog: Catalog = decode(bytes)?;
        catalog.identity.validate_producer()?;
        if &catalog.identity != expected {
            return Err(invalid("shadow atlas source or raster identity mismatch"));
        }
        Self::validate(catalog, grant.tiles)
    }

    fn validate(catalog: Catalog, max_tiles: usize) -> Result<Self, WorldError> {
        let prefix = catalog.identity.prefix()?;
        let bytes = catalog.identity.grid.body_bytes()?;
        if catalog.tiles.len() > max_tiles {
            return Err(invalid("shadow atlas catalog exceeds its tile grant"));
        }
        if !catalog
            .tiles
            .windows(2)
            .all(|pair| pair[0].coord < pair[1].coord)
        {
            return Err(invalid(
                "shadow atlas tile coordinates must be strictly row-major",
            ));
        }
        for tile in &catalog.tiles {
            tile.validate(catalog.identity.grid, bytes)?;
        }
        Ok(Self { catalog, prefix })
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, WorldError> {
        encode(&self.catalog)
    }

    pub fn read(
        vfs: &Vfs,
        expected: &AtlasIdentity,
        grant: CatalogGrant,
    ) -> Result<Self, WorldError> {
        require_packed(vfs)?;
        let key = expected.catalog_key()?;
        let len = vfs.resource_len(&key).map_err(|e| resource_io(&key, e))?;
        if len > grant.bytes {
            return Err(invalid("shadow atlas catalog exceeds its byte grant"));
        }
        let read = vfs
            .read_range_exact_measured(&key, 0..len, len)
            .map_err(|e| resource_io(&key, e))?;
        Self::from_bytes(&read.bytes, expected, grant)
    }

    pub fn tile(&self, coord: TileCoord) -> Option<&TileEntry> {
        let index = self
            .catalog
            .tiles
            .binary_search_by_key(&coord, |entry| entry.coord)
            .ok()?;
        self.catalog.tiles.get(index)
    }

    pub fn tile_count(&self) -> usize {
        self.catalog.tiles.len()
    }

    /// Read one whole packed layer, charging the caller's remaining byte grant
    /// before I/O. An absent catalog entry reads nothing and proves nothing.
    pub fn read_tile(
        &self,
        vfs: &Vfs,
        coord: TileCoord,
        remaining_bytes: &mut u64,
    ) -> Result<Option<Vec<u8>>, WorldError> {
        let Some(tile) = self.tile(coord) else {
            return Ok(None);
        };
        require_packed(vfs)?;
        let len = tile.body_bytes;
        *remaining_bytes = remaining_bytes
            .checked_sub(len)
            .ok_or_else(|| invalid("shadow atlas tile exceeds its byte grant"))?;
        let key = tile_key(&self.prefix, coord);
        let read = vfs
            .read_range_exact_measured(&key, 0..len, len)
            .map_err(|e| resource_io(&key, e))?;
        if d32_digest(&read.bytes, len)? != tile.body_blake3 {
            return Err(invalid(format!(
                "shadow atlas tile digest mismatch at {key}"
            )));
        }
        Ok(Some(read.bytes))
    }
}

fn require_packed(vfs: &Vfs) -> Result<(), WorldError> {
    if !vfs.is_packed_snapshot() {
        return Err(invalid(
            "shadow atlas requires an immutable packed snapshot",
        ));
    }
    Ok(())
}

fn catalog_key(prefix: &str) -> String {
    format!("{prefix}/catalog.json")
}

fn tile_key(prefix: &str, coord: TileCoord) -> String {
    format!("{prefix}/tiles/{}_{}.d32", coord.x, coord.y)
}

fn d32_digest(bytes: &[u8], expected_bytes: u64) -> Result<[u8; 32], WorldError> {
    let (words, remainder) = bytes.as_chunks::<4>();
    if bytes.len() as u64 != expected_bytes
        || !remainder.is_empty()
        || words
            .iter()
            .any(|word| !(0.0..=1.0).contains(&f32::from_le_bytes(*word)))
    {
        return Err(invalid("invalid little-endian shadow atlas D32 payload"));
    }
    Ok(*blake3::hash(bytes).as_bytes())
}

#[cfg(test)]
mod tests;
