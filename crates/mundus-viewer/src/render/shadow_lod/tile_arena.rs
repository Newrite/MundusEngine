//! Prepare one immutable world-space caster arena shared by all sun tiles.

use super::{
    tile_coverage::TileGrid,
    tile_geometry::{caster_instance, local_caster_bounds},
    tile_payload::{
        CasterAlpha, CasterGeometry, PayloadError, ShadowPagePayloads, ShadowPageSource,
    },
    tile_selected::SelectedOpaqueCohort,
};
use mundus_world::{MeshGeometry, MipTail, PlacementPageId, PlacementPages, TextureLayout};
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
    pub paired_index_digest: Option<blake3::Hash>,
}

pub struct AlphaUpload {
    pub layout: MipTail,
    pub data: Box<[u8]>,
    pub receipts: Option<Box<AlphaMipDigests>>,
}

/// Logical mesh tier and winding representation under one packed caster owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct MeshVariant {
    pub slot: usize,
    pub level: usize,
    pub paired_indices: bool,
}

impl MeshVariant {
    pub fn full_detail(slot: usize) -> Self {
        Self {
            slot,
            level: 0,
            paired_indices: false,
        }
    }
}

#[derive(Clone, Copy)]
pub struct MeshVariantRequest {
    pub mesh_id: &'static str,
    pub level: usize,
    pub paired_indices: bool,
}

pub struct AlphaMipDigests {
    layout: TextureLayout,
    digests: Box<[blake3::Hash]>,
}

impl AlphaMipDigests {
    fn from_chain(layout: TextureLayout, data: &[u8]) -> Option<Self> {
        if u64::try_from(data.len()).ok()? != layout.byte_len() {
            return None;
        }
        let digests = (0..layout.mip_count())
            .map(|mip| {
                let tail = layout.tail(mip)?;
                let start = usize::try_from(tail.range.start).ok()?;
                Some(blake3::hash(data.get(start..)?))
            })
            .collect::<Option<Box<[_]>>>()?;
        Some(Self { layout, digests })
    }

    pub(super) fn matches(&self, first_mip: u32, tail: &MipTail, digest: blake3::Hash) -> bool {
        self.digests.get(first_mip as usize) == Some(&digest)
            && self.layout.tail(first_mip).as_ref() == Some(tail)
    }
}

pub struct CasterArenaUpload {
    pub(super) selected: Option<Arc<SelectedOpaqueCohort>>,
    pub source: ShadowPageSource,
    pub payloads: ShadowPagePayloads,
    pub pages: BTreeMap<PlacementPageId, PageUpload>,
    pub meshes: BTreeMap<MeshVariant, MeshUpload>,
    pub alpha: BTreeMap<usize, AlphaUpload>,
    pub pose_count: u32,
    pub body_bytes: u64,
    pub provenance_bytes: u64,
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
    variants: &[MeshVariantRequest],
    cancel: &AtomicBool,
) -> Result<CasterArenaUpload, ArenaError> {
    let source = ShadowPageSource::from_pages(placements)?;
    build_upload(source, None, grid, apron, limits, variants, cancel)
}

/// Builds the same packed raster inputs under one retained physical writer address.
pub(super) fn build_selected_caster_upload(
    source: &ShadowPageSource,
    writer: Arc<SelectedOpaqueCohort>,
    grid: Arc<TileGrid>,
    apron: u32,
    limits: ArenaLimits,
    cancel: &AtomicBool,
) -> Result<CasterArenaUpload, ArenaError> {
    if !Arc::ptr_eq(source.placements(), writer.placements()) || !writer.assets_current() {
        return Err(ArenaError::UnavailableCaster);
    }
    let source = source.select(writer.pages.clone())?;
    build_upload(source, Some(writer), grid, apron, limits, &[], cancel)
}

fn build_upload(
    source: ShadowPageSource,
    selected: Option<Arc<SelectedOpaqueCohort>>,
    grid: Arc<TileGrid>,
    apron: u32,
    limits: ArenaLimits,
    variants: &[MeshVariantRequest],
    cancel: &AtomicBool,
) -> Result<CasterArenaUpload, ArenaError> {
    let mut packet_limit = limits.packet_bytes;
    if let Some(writer) = &selected {
        charge(
            &mut packet_limit,
            writer.bytes().ok_or(ArenaError::Capacity)?,
        )?;
    }
    let mut payloads = source.catalog(grid, apron, limits.tile_links, packet_limit)?;
    let variants = variants
        .iter()
        .filter_map(|request| {
            Some(MeshVariant {
                slot: source
                    .world()
                    .meshes()
                    .iter()
                    .position(|asset| asset.id == request.mesh_id)?,
                level: request.level,
                paired_indices: request.paired_indices,
            })
        })
        .collect::<Vec<_>>();
    let mut pages = BTreeMap::new();
    let mut mesh_slots = BTreeSet::new();
    let mut alpha_slots = BTreeSet::new();
    let mut alpha_receipt_slots = BTreeSet::new();
    let mut body = limits.body_bytes;
    let mut pose_count = 0_u32;
    for descriptor in source.descriptors() {
        if cancel.load(Ordering::Acquire) {
            return Err(ArenaError::Cancelled);
        }
        let id = descriptor.id;
        let request = payloads.request(id).ok_or(ArenaError::UnavailableCaster)?;
        let packet = source.prepare(request, limits.body_bytes, packet_limit)?;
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
                if variants.iter().any(|variant| variant.slot == mesh) {
                    alpha_receipt_slots.insert(texture);
                }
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
        let asset = &source.world().meshes()[slot];
        let variant = raster_variant(&source, slot).ok_or(ArenaError::UnavailableCaster)?;
        let level = asset
            .lods
            .get(variant.level)
            .ok_or(ArenaError::UnavailableCaster)?;
        let vertex_bytes = u64::from(level.vertices) * 20;
        let index_bytes = u64::from(level.indices) * 4;
        charge(&mut body, vertex_bytes + index_bytes)?;
        let read_limit = asset.byte_len().ok_or(ArenaError::UnavailableCaster)?;
        let read_limit = if selected.is_some() {
            read_limit.min(limits.body_bytes)
        } else {
            read_limit
        };
        let cooked = source.read_mesh_level(slot, variant.level, read_limit)?;
        let mesh = pack_mesh(cooked);
        if source
            .selection()
            .is_some_and(|s| s.index_count != mesh.index_count)
        {
            return Err(ArenaError::UnavailableCaster);
        }
        meshes.insert(variant, mesh);
    }
    let packet_available = limits.packet_bytes.saturating_sub(payloads.bytes());
    let mut packet_remaining = packet_limit.saturating_sub(payloads.bytes());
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
        let receipt_bytes = (std::mem::size_of::<AlphaMipDigests>()
            + std::mem::size_of::<blake3::Hash>() * layout.mip_count as usize)
            as u64;
        let receipts = if alpha_receipt_slots.contains(&slot)
            && charge(&mut packet_remaining, receipt_bytes).is_ok()
        {
            let texture_layout = TextureLayout::new(layout.width, layout.height)
                .ok_or(ArenaError::UnavailableCaster)?;
            Some(Box::new(
                AlphaMipDigests::from_chain(texture_layout, &data)
                    .ok_or(ArenaError::UnavailableCaster)?,
            ))
        } else {
            None
        };
        alpha.insert(
            slot,
            AlphaUpload {
                layout,
                data,
                receipts,
            },
        );
    }
    // Base geometry and alpha take priority. Optional variants share the
    // existing GPU budget and retain a separate bound on added upload work.
    let mut variant_budget = body.min(8 << 20);
    for key in variants {
        if cancel.load(Ordering::Acquire) {
            return Err(ArenaError::Cancelled);
        }
        if !meshes.contains_key(&MeshVariant::full_detail(key.slot)) || meshes.contains_key(&key) {
            continue;
        }
        let asset = &source.world().meshes()[key.slot];
        let Some(lod) = asset.lods.get(key.level) else {
            continue;
        };
        let index_count = if key.paired_indices {
            lod.indices / 2
        } else {
            lod.indices
        };
        let charge_bytes = u64::from(lod.vertices) * 20 + u64::from(index_count) * 4;
        if charge_bytes > variant_budget {
            continue;
        }
        let Ok(mut geometry) = source.read_mesh_level(key.slot, key.level, 8 << 20) else {
            continue;
        };
        let paired_index_digest = if key.paired_indices {
            let Some(indices) = crate::geometry::paired_cards::indices(&geometry) else {
                continue;
            };
            if indices.len() != index_count as usize {
                continue;
            }
            geometry.indices = indices.to_vec();
            Some(crate::geometry::paired_cards::index_digest(&indices))
        } else {
            None
        };
        let mut mesh = pack_mesh(geometry);
        if mesh.vertex.len() as u64 + mesh.index.len() as u64 != charge_bytes {
            continue;
        }
        charge(&mut variant_budget, charge_bytes)?;
        charge(&mut body, charge_bytes)?;
        mesh.paired_index_digest = paired_index_digest;
        meshes.insert(key, mesh);
    }
    Ok(CasterArenaUpload {
        selected,
        source,
        payloads,
        pages,
        meshes,
        alpha,
        pose_count,
        body_bytes: limits.body_bytes - body,
        provenance_bytes: packet_available - packet_remaining,
    })
}

pub(super) fn raster_variant(source: &ShadowPageSource, slot: usize) -> Option<MeshVariant> {
    match source.selection() {
        Some(selected) if selected.mesh == slot => Some(MeshVariant {
            slot,
            level: selected.level,
            paired_indices: false,
        }),
        Some(_) => None,
        None => Some(MeshVariant::full_detail(slot)),
    }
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
        paired_index_digest: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_receipts_bind_exact_non_square_window_and_bytes() {
        let layout = TextureLayout::new(7, 19).unwrap();
        let data: Vec<_> = (0..layout.byte_len()).map(|byte| byte as u8).collect();
        let receipts = AlphaMipDigests::from_chain(layout, &data).unwrap();
        let tail = layout.tail(1).unwrap();
        let digest = blake3::hash(&data[tail.range.start as usize..]);
        assert!(receipts.matches(1, &tail, digest));
        assert!(!receipts.matches(2, &tail, digest));
        assert!(!receipts.matches(1, &tail, blake3::hash(&data)));
        let mut shifted = tail;
        shifted.range.start += 1;
        assert!(!receipts.matches(1, &shifted, digest));
        assert!(AlphaMipDigests::from_chain(layout, &data[1..]).is_none());
    }
}
