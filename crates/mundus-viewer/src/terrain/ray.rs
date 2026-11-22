//! Room-local triangles from the currently bound Wilderness raster draw.
//! Resolve a base-page demand after terrain publication. Cache the resulting Arc by
//! its key and resolve the same demand again before installing asynchronous BLAS work.
//! A changed key or absent draw invalidates the old coverage. Fine and coarse near
//! draws, fallback tiles and stitched overview tiles all use the same sample encoding.
//! Positions are local to the room root; both kinds of raster draw use identity transforms.
//! The consumer owns GPU submission, per-view demand, and fallback during preparation.
use super::{Buffer, Cell, FrameBudget, Room, SurfaceMaterial, TerrainStream, streamed};
use bevy::{mesh::Indices, prelude::*};
use mundus_world::{TerrainLayout, TerrainLod, TerrainTile};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

/// Insert at startup to retain shader position/color evidence while terrain is resident.
/// The existing raster admission bounds the extra host rows to 32 bytes per vertex
/// versus at least 60 raster bytes per vertex. Track these host bytes separately.
/// Captured positions, albedo and indices remain charged through their last Arc.
#[derive(Clone, Resource)]
pub(crate) struct TerrainRaySources {
    raw: Arc<AtomicU64>,
    positioned: Arc<AtomicU64>,
    limit: u64,
}

struct Charge {
    counter: Arc<AtomicU64>,
    bytes: u64,
}
impl Drop for Charge {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

pub(super) struct RasterSamples {
    rows: streamed::SurfaceSamples,
    _charge: Charge,
}

pub(crate) struct TerrainRayGeometry {
    pub positions: Box<[[f32; 3]]>,
    pub albedo: Box<[[f32; 3]]>,
    pub indices: Box<[u32]>,
    _charge: Charge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum TerrainRayTile {
    Near { coord: Cell, lod: TerrainLod },
    Overview { tile: TerrainTile, stitch_mask: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct TerrainRayKey {
    pub space: Arc<str>,
    pub root: Entity,
    pub room_revision: u64,
    pub tile: TerrainRayTile,
    pub generation: u64,
    pub edit_epoch: u64,
    /// A cut can reuse its generation while an edit replaces an individual draw.
    pub material: AssetId<SurfaceMaterial>,
}

pub(crate) struct TerrainRayPage<'a> {
    pub key: TerrainRayKey,
    surface: &'a Buffer,
}
impl<'a> TerrainRayPage<'a> {
    pub(super) fn new(
        space: &Arc<str>,
        room: &Room,
        tile: TerrainRayTile,
        generation: u64,
        edit_epoch: u64,
        surface: &'a Buffer,
    ) -> Self {
        Self {
            key: TerrainRayKey {
                space: space.clone(),
                root: room.root,
                room_revision: room.revision,
                tile,
                generation,
                edit_epoch,
                material: surface.material.id(),
            },
            surface,
        }
    }
    pub(crate) fn bounds(&self) -> bevy::camera::primitives::Aabb {
        self.surface.bounds
    }

    pub(crate) fn geometry_bytes(&self) -> u64 {
        u64::from(self.surface.geometry.vertices) * 24
            + u64::from(self.surface.geometry.indices) * 4
    }
}

impl TerrainRaySources {
    pub(crate) fn new(geometry_bytes: u64) -> Self {
        Self {
            raw: Default::default(),
            positioned: Default::default(),
            limit: geometry_bytes,
        }
    }

    /// Sum of retained surface-row payloads and sum of positioned payloads. Outstanding
    /// workers and staged edits are charged, as are caller-held, retired geometry Arcs.
    pub(crate) fn resident_bytes(&self) -> (u64, u64) {
        (
            self.raw.load(Ordering::Relaxed),
            self.positioned.load(Ordering::Relaxed),
        )
    }
    pub(super) fn retain(&self, page: &streamed::Page) -> RasterSamples {
        let rows = page.surface_samples();
        let bytes = rows.bytes() as u64;
        self.raw.fetch_add(bytes, Ordering::Relaxed);
        RasterSamples {
            rows,
            _charge: Charge {
                counter: self.raw.clone(),
                bytes,
            },
        }
    }

    /// Call on a cache miss, with the same wall-clock budget across all demands this frame.
    /// A missing source or exhausted budget leaves coverage unknown and can be retried.
    pub(crate) fn capture(
        &self,
        page: &TerrainRayPage,
        meshes: &Assets<Mesh>,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) -> Option<Arc<TerrainRayGeometry>> {
        let surface = page.surface;
        let samples = &surface.ray.as_ref()?.rows;
        let mesh = meshes.get(&surface.geometry.handle)?;
        let ordinals = mesh
            .try_attribute(Mesh::ATTRIBUTE_POSITION)
            .ok()?
            .as_float3()?;
        let Indices::U32(indices) = mesh.try_indices().ok()? else {
            return None;
        };
        if ordinals.len() != surface.geometry.vertices as usize
            || indices.len() != surface.geometry.indices as usize
        {
            return None;
        }
        let bytes = page.geometry_bytes();
        budget.run(|| {
            self.positioned
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(bytes).filter(|total| *total <= self.limit)
                })
                .ok()?;
            let charge = Charge {
                counter: self.positioned.clone(),
                bytes,
            };
            let mut positions = Vec::with_capacity(ordinals.len());
            let mut albedo = Vec::with_capacity(ordinals.len());
            for (i, &ordinal) in ordinals.iter().enumerate() {
                let (p, color) = samples.vertex(i, ordinal)?;
                positions.push(p);
                albedo.push(color);
            }
            Some(Arc::new(TerrainRayGeometry {
                positions: positions.into_boxed_slice(),
                albedo: albedo.into_boxed_slice(),
                indices: indices.as_slice().into(),
                _charge: charge,
            }))
        })
    }
}

impl TerrainStream {
    fn ray_room(&self, space: &str, root: Entity) -> Option<(&Arc<str>, &Room)> {
        self.rooms
            .get_key_value(space)
            .filter(|(_, room)| room.root == root && room.allowed && !room.failed)
    }

    pub(crate) fn ray_layout(&self, space: &str, root: Entity) -> Option<TerrainLayout> {
        Some(self.ray_room(space, root)?.1.source.layout)
    }

    /// An old allocation remains visible during an atomic edit. Ray jobs can consume the
    /// editor revision only once the full resident edit (including any overview) commits.
    pub(crate) fn committed_editor_ray_layout(
        &self,
        space: &str,
        root: Entity,
    ) -> Option<TerrainLayout> {
        let (_, room) = self.ray_room(space, root)?;
        let current = if room.source.local() {
            room.live.revision_committed()
        } else {
            // Edits entirely outside resident draws need no replacement allocation.
            room.bootstrap.is_none() && !room.edits.pending()
        };
        (room.source.is_editor() && current).then_some(room.source.layout)
    }

    /// Resolve one bounded demand in base-page coordinates. A large overview tile may
    /// satisfy several coordinates with the same key. No scan of all resident pages.
    pub(crate) fn ray_page_at(
        &self,
        space: &str,
        root: Entity,
        coord: Cell,
    ) -> Option<TerrainRayPage<'_>> {
        let (space, room) = self.ray_room(space, root)?;
        room.source.index(coord)?;
        if let Some(draw) = room.page(coord).filter(|draw| draw.visible) {
            let allocation = draw
                .fine
                .as_ref()
                .map_or(&draw.coarse, |fine| &fine.allocation);
            let req = &allocation.request;
            return Some(TerrainRayPage::new(
                space,
                room,
                TerrainRayTile::Near {
                    coord,
                    lod: req.lod,
                },
                req.generation,
                req.edit_epoch,
                &allocation.buffers.surface,
            ));
        }
        self.overview.ray_page_at(space, room, coord)
    }
}
