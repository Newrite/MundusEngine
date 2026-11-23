//! Prepare one immutable world-space caster arena shared by all sun tiles.

use super::{
    tile_coverage::TileGrid,
    tile_geometry::{caster_instance, local_caster_bounds},
    tile_payload::{
        CasterAlpha, CasterGeometry, PayloadError, ShadowPagePayloads, ShadowPageSource,
    },
};
use mundus_world::{MeshGeometry, MipTail, PlacementPageId, PlacementPages};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub struct ArenaLimits {
    pub body_bytes: u64,
    pub packet_bytes: u64,
    pub tile_links: u64,
}

pub struct PageUpload {
    pub first_pose: u32,
    pub pose_count: u32,
    pub affines: Box<[u8]>,
    pub bounds: Box<[u8]>,
}

pub struct MeshUpload {
    pub vertex: Box<[u8]>,
    pub index: Box<[u8]>,
    pub index_count: u32,
}

pub struct AlphaUpload {
    pub layout: MipTail,
    pub data: Box<[u8]>,
}

pub struct CasterArenaUpload {
    pub source: ShadowPageSource,
    pub payloads: ShadowPagePayloads,
    pub pages: BTreeMap<PlacementPageId, PageUpload>,
    pub meshes: BTreeMap<usize, MeshUpload>,
    pub alpha: BTreeMap<usize, AlphaUpload>,
    pub pose_count: u32,
    pub body_bytes: u64,
}

#[derive(Debug)]
pub enum ArenaError {
    Cancelled,
    Source(PayloadError),
    Capacity,
    UnavailableCaster,
}

impl From<PayloadError> for ArenaError {
    fn from(error: PayloadError) -> Self {
        Self::Source(error)
    }
}

/// Runs on the I/O worker. Poses and world bounds are produced once per page.
/// Tile compaction can address their shared absolute GPU ranges afterward.
pub fn build_caster_upload(
    placements: Arc<PlacementPages>,
    grid: Arc<TileGrid>,
    apron: u32,
    limits: ArenaLimits,
    cancel: &AtomicBool,
) -> Result<CasterArenaUpload, ArenaError> {
    let source = ShadowPageSource::from_pages(placements.clone())?;
    let mut payloads = source.catalog(grid, apron, limits.tile_links, limits.packet_bytes)?;
    let mut pages = BTreeMap::new();
    let mut mesh_slots = BTreeSet::new();
    let mut alpha_slots = BTreeSet::new();
    let mut body = limits.body_bytes;
    let mut pose_count = 0_u32;
    for descriptor in placements.pages() {
        if cancel.load(Ordering::Acquire) {
            return Err(ArenaError::Cancelled);
        }
        let id = descriptor.id;
        let request = payloads.request(id).ok_or(ArenaError::UnavailableCaster)?;
        let packet = source.prepare(request, limits.body_bytes, limits.packet_bytes)?;
        if packet.unresolved != 0 {
            return Err(ArenaError::UnavailableCaster);
        }
        let count = u32::try_from(packet.poses.len()).map_err(|_| ArenaError::Capacity)?;
        let old = pose_count;
        pose_count = pose_count.checked_add(count).ok_or(ArenaError::Capacity)?;
        charge(&mut body, u64::from(count) * 80)?;
        let mut affines = vec_with_capacity(u64::from(count) * 48)?;
        let mut bounds = vec_with_capacity(u64::from(count) * 32)?;
        for group in &packet.groups {
            let CasterGeometry::Mesh(mesh) = group.key.geometry else {
                return Err(ArenaError::UnavailableCaster);
            };
            mesh_slots.insert(mesh);
            if let CasterAlpha::Mask {
                texture: Some(texture),
                ..
            } = group.key.alpha
            {
                alpha_slots.insert(texture);
            }
            let local = local_caster_bounds(source.world(), group.key.geometry)
                .ok_or(ArenaError::UnavailableCaster)?;
            for &pose in &packet.poses[group.instances.clone()] {
                let caster = caster_instance(local, pose).ok_or(ArenaError::UnavailableCaster)?;
                affines.extend(
                    caster
                        .affine
                        .into_iter()
                        .flatten()
                        .flat_map(f32::to_le_bytes),
                );
                for [x, y, z] in [caster.bounds.low, caster.bounds.high] {
                    bounds.extend([x, y, z, 0.].into_iter().flat_map(f32::to_le_bytes));
                }
            }
        }
        pages.insert(
            id,
            PageUpload {
                first_pose: old,
                pose_count: count,
                affines: affines.into_boxed_slice(),
                bounds: bounds.into_boxed_slice(),
            },
        );
        payloads.publish(packet)?;
    }

    let mut meshes = BTreeMap::new();
    for slot in mesh_slots {
        if cancel.load(Ordering::Acquire) {
            return Err(ArenaError::Cancelled);
        }
        let asset = &source.world().meshes[slot];
        let level = asset.lods.first().ok_or(ArenaError::UnavailableCaster)?;
        let vertex_bytes = u64::from(level.vertices) * 20;
        let index_bytes = u64::from(level.indices) * 4;
        charge(&mut body, vertex_bytes + index_bytes)?;
        let read_limit = asset.byte_len().ok_or(ArenaError::UnavailableCaster)?;
        let cooked = source.read_mesh(slot, read_limit)?;
        meshes.insert(slot, pack_mesh(cooked));
    }
    let mut alpha = BTreeMap::new();
    for slot in alpha_slots {
        if cancel.load(Ordering::Acquire) {
            return Err(ArenaError::Cancelled);
        }
        let layout = source
            .alpha_tail(slot)
            .ok_or(ArenaError::UnavailableCaster)?;
        charge(&mut body, layout.range.end)?;
        let data = source
            .read_alpha(slot, layout.range.end)?
            .bytes
            .into_boxed_slice();
        alpha.insert(slot, AlphaUpload { layout, data });
    }
    Ok(CasterArenaUpload {
        source,
        payloads,
        pages,
        meshes,
        alpha,
        pose_count,
        body_bytes: limits.body_bytes - body,
    })
}

pub(super) fn pack_mesh(cooked: MeshGeometry) -> MeshUpload {
    let index_count = cooked.indices.len() as u32;
    let vertex = cooked
        .vertices
        .into_iter()
        .flat_map(|vertex| vertex.position.into_iter().chain(vertex.uv))
        .flat_map(f32::to_le_bytes)
        .collect();
    let index = cooked
        .indices
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    MeshUpload {
        vertex,
        index,
        index_count,
    }
}

fn charge(remaining: &mut u64, bytes: u64) -> Result<(), ArenaError> {
    *remaining = remaining.checked_sub(bytes).ok_or(ArenaError::Capacity)?;
    Ok(())
}

fn vec_with_capacity(bytes: u64) -> Result<Vec<u8>, ArenaError> {
    let mut out = Vec::new();
    let capacity = usize::try_from(bytes).map_err(|_| ArenaError::Capacity)?;
    out.try_reserve_exact(capacity)
        .map_err(|_| ArenaError::Capacity)?;
    Ok(out)
}
