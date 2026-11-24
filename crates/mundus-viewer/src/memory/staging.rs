//! Per-request staging costs for streamed texture tails and mesh LODs.
//!
//! Sizes describe requested payload/storage bytes. Allocator metadata, driver
//! allocation granularity, slab backing and GPU resident allocations are separate.

use bevy::{math::Mat4, render::mesh::MeshMetadata, render::renderer::RenderAdapter};
use mundus_vfs::RangeReadMemoryBound;
use mundus_world::{
    MeshAsset, MeshVertex, MipTail, RotationKey, RotationTrack, SkinJoint, SkinLayout,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StagingCost {
    /// Peak during the worker task. The read scratch drops before mesh decode;
    /// the VFS output stays alive through decode and conversion.
    pub(crate) host_read_peak_bytes: u64,
    /// Host asset data at render preparation, including any retained CPU sidecars.
    /// Bevy moves the arrays into the render world and drops them after preparation.
    pub(crate) host_prepare_bytes: u64,
    /// Mapped upload buffers. These can overlap the render source and remain
    /// alive after preparation until the submission has completed.
    pub(crate) gpu_upload_bytes: u64,
    /// Conservative size of CPU sidecars transferred to the mesh/shadow owners.
    /// These follow residency and are already included in the host phase costs.
    pub(crate) host_retained_bytes: u64,
}

impl StagingCost {
    /// Charge mapped upload memory against host headroom without summing
    /// mutually exclusive worker and render preparation peaks.
    pub(crate) fn host_peak_bytes(self) -> Option<u64> {
        Some(
            self.host_read_peak_bytes
                .max(self.host_prepare_bytes.checked_add(self.gpu_upload_bytes)?),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TextureRowPitch(u32);

impl TextureRowPitch {
    // Use WebGPU's copy-row alignment as an estimate when the implementation
    // does not expose the queue's staging strategy.
    pub(crate) const FALLBACK: Self = Self(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);

    /// Read once from the selected adapter. This is the *queue* copy pitch
    /// from wgpu-hal 30.0.2. Explicit buffer-to-texture copies have separate
    /// alignment validation.
    pub(crate) fn for_adapter(adapter: &RenderAdapter) -> Self {
        match adapter.get_info().backend {
            #[cfg(any(
                windows,
                target_os = "linux",
                target_os = "android",
                target_os = "freebsd"
            ))]
            wgpu::Backend::Vulkan => {
                // SAFETY: The adapter guard keeps the handle alive and this
                // reads the cached physical device limits.
                let Some(adapter) = (unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }) else {
                    return Self::FALLBACK;
                };
                let pitch = adapter
                    .physical_device_capabilities()
                    .properties()
                    .limits
                    .optimal_buffer_copy_row_pitch_alignment;
                u32::try_from(pitch)
                    .ok()
                    .filter(|pitch| pitch.is_power_of_two())
                    .map_or(Self::FALLBACK, |pitch| Self(pitch.max(4)))
            }
            #[cfg(not(target_arch = "wasm32"))]
            wgpu::Backend::Metal | wgpu::Backend::Gl | wgpu::Backend::Noop => Self(4),
            _ => Self::FALLBACK,
        }
    }
}

pub(crate) fn texture(
    tail: &MipTail,
    read: RangeReadMemoryBound,
    row_pitch: TextureRowPitch,
) -> Option<StagingCost> {
    let extent = wgpu::Extent3d {
        width: tail.width,
        height: tail.height,
        depth_or_array_layers: 1,
    };
    let dimension = wgpu::TextureDimension::D2;
    if tail.width == 0
        || tail.height == 0
        || tail.mip_count != extent.max_mips(dimension)
        || tail.range.end.checked_sub(tail.range.start)? != read.output_bytes
    {
        return None;
    }
    let texel_size = tail.format.bytes_per_texel();
    let mut payload_bytes = 0u64;
    let mut gpu_upload_bytes = 0u64;
    for mip in 0..tail.mip_count {
        let mip = extent.mip_level_size(mip, dimension);
        let row_bytes = mip.width.checked_mul(texel_size)?;
        // wgpu's create_texture_with_data calculates each mip's input byte
        // count in u32 before passing the tight slice to Queue::write_texture.
        let mip_bytes = row_bytes.checked_mul(mip.height)?;
        payload_bytes = payload_bytes.checked_add(u64::from(mip_bytes))?;
        row_bytes.checked_add(row_pitch.0)?;
        let padded_row = row_bytes.checked_next_multiple_of(row_pitch.0)?;
        // wgpu-core's repacking path allocates a full padded *final* row too.
        // One buffer per mip is queued, so their sizes are additive.
        let staging_bytes = u64::from(padded_row).checked_mul(u64::from(mip.height))?;
        gpu_upload_bytes = gpu_upload_bytes.checked_add(staging_bytes)?;
    }
    if payload_bytes != read.output_bytes {
        return None;
    }
    Some(StagingCost {
        host_read_peak_bytes: payload_bytes.checked_add(read.verification_scratch_bytes)?,
        host_prepare_bytes: payload_bytes,
        gpu_upload_bytes,
        host_retained_bytes: 0,
    })
}

pub(crate) fn mesh(
    asset: &MeshAsset,
    level: usize,
    read: RangeReadMemoryBound,
    certify_pair: bool,
) -> Option<StagingCost> {
    let lod = asset.lods.get(level)?;
    let geometry_bytes = asset.geometry_bytes(level)?;
    if geometry_bytes.checked_add(asset.skin.map_or(0, |skin| skin.rig_bytes))? != read.output_bytes
    {
        return None;
    }
    let mut read_peak = read
        .output_bytes
        .checked_add(read.verification_scratch_bytes)?;
    let vertices = u64::from(lod.vertices);
    let base_vertex_bytes = vertices.checked_mul(size_of::<MeshVertex>() as u64)?;
    let mut conversion_overlap = base_vertex_bytes;
    let mut retained_bytes = 0;
    if let Some(skin) = asset.skin {
        let rig_bytes = decoded_rig_bound(skin)?;
        let joints = u64::from(skin.joint_count);
        let matrices = joints.checked_mul(size_of::<Mat4>() as u64)?;
        let bind_scratch =
            joints.checked_mul((size_of::<(f64, u32)>() + size_of::<bool>()) as u64)?;
        retained_bytes = rig_bytes.checked_add(matrices)?;
        // Bevy's position/normal/UV arrays replace the decoded vertex array
        // before skin influences are split. Validation keeps the bind-pose
        // arrays live temporarily. Indices move unchanged.
        let influences = asset
            .vertex_stride()
            .checked_sub(
                size_of::<MeshVertex>() as u64
                    + if asset.tangents {
                        size_of::<[f32; 4]>() as u64
                    } else {
                        0
                    },
            )?
            .checked_mul(vertices)?;
        conversion_overlap = base_vertex_bytes
            .checked_add(rig_bytes)?
            .max(retained_bytes.checked_add(influences.max(bind_scratch))?);
    } else if certify_pair && lod.indices.is_multiple_of(6) {
        let index_bytes = u64::from(lod.indices).checked_mul(size_of::<u32>() as u64)?;
        retained_bytes = index_bytes / 2;
        // Pair certification precedes conversion. It builds a BTreeMap with
        // at most one orientation entry per triangle and a half-sized index
        // Vec, which can overlap its Arc during conversion to a slice.
        let triangles = u64::from(lod.indices / 3);
        let pair_scratch =
            pair_tree_bound(triangles)?.checked_add(retained_bytes.checked_mul(2)?)?;
        conversion_overlap = pair_scratch.max(base_vertex_bytes.checked_add(retained_bytes)?);
    }
    read_peak = read_peak.max(
        read.output_bytes
            .checked_add(geometry_bytes)?
            .checked_add(conversion_overlap)?,
    );
    // Bevy packs interleaved vertex data directly into a mapped queue buffer
    // and writes u32 indices separately. Its extraction also computes an AABB,
    // so there is a MeshMetadata upload. Strides are already 4-byte aligned;
    // reserve one extra word for wgpu's mapped-at-creation VERTEX size bump
    // when Bevy selects a dedicated slab. Shared slabs omit that extra word.
    let gpu_upload_bytes = geometry_bytes
        .checked_add(size_of::<MeshMetadata>() as u64)?
        .checked_add(wgpu::COPY_BUFFER_ALIGNMENT)?;
    Some(StagingCost {
        host_read_peak_bytes: read_peak,
        host_prepare_bytes: geometry_bytes.checked_add(retained_bytes)?,
        gpu_upload_bytes,
        host_retained_bytes: retained_bytes,
    })
}

fn decoded_rig_bound(skin: SkinLayout) -> Option<u64> {
    // Validated rigs have at most one track per joint. Each RotationKey must
    // occupy at least this many bytes, including serde's positional struct
    // syntax and the shortest numeric spellings. Allow for Vec growth and the
    // minimum first allocation of four elements per nonempty Vec.
    const MIN_JSON_KEY_BYTES: u64 = b"[0,[0,0,0,0]]".len() as u64;
    let joints = u64::from(skin.joint_count);
    let joint_and_track_capacity = joints.checked_mul(2)?.max(4);
    let key_capacity = (skin.rig_bytes / MIN_JSON_KEY_BYTES)
        .checked_mul(2)?
        .checked_add(joints.checked_mul(4)?)?;
    joint_and_track_capacity
        .checked_mul((size_of::<SkinJoint>() + size_of::<RotationTrack>()) as u64)?
        .checked_add(key_capacity.checked_mul(size_of::<RotationKey>() as u64)?)
}

fn pair_tree_bound(triangles: u64) -> Option<u64> {
    // Conservative reservation for the current std BTreeMap layout on a
    // 64-bit target. Each non-root node holds at least five keys. A node's
    // eleven 60-byte keys, values, 12 child pointers and header fit in 1 KiB.
    (triangles / 5 + 1).checked_mul(1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_vfs::Vfs;
    use mundus_world::{Bounds, MeshLod, TextureLayout};

    #[test]
    fn odd_width_texture_tail_stages_every_full_padded_row() {
        let layout = TextureLayout::new(65, 3).unwrap();
        let tail = layout.tail(0).unwrap();
        let read = Vfs::range_read_memory_bound(tail.range.clone(), layout.byte_len()).unwrap();
        let cost = texture(&tail, read, TextureRowPitch(256)).unwrap();

        // 65 texels require a 512-byte row. The remaining six mips each
        // have a height of one and still require 256 bytes apiece.
        assert_eq!(cost.gpu_upload_bytes, 3 * 512 + 6 * 256);
        assert_eq!(cost.host_read_peak_bytes, 2 * layout.byte_len());
        assert_eq!(cost.host_peak_bytes(), Some(layout.byte_len() + 3072));
        assert_eq!(
            texture(&tail, read, TextureRowPitch(4))
                .unwrap()
                .gpu_upload_bytes,
            layout.byte_len()
        );
    }

    #[test]
    fn two_channel_tails_use_linear_texel_size_and_the_adapter_pitch() {
        let layout =
            TextureLayout::with_format(65, 3, mundus_world::TextureFormat::NormalXy).unwrap();
        let tail = layout.tail(0).unwrap();
        let read = Vfs::range_read_memory_bound(tail.range.clone(), layout.byte_len()).unwrap();
        let cost = texture(&tail, read, TextureRowPitch(256)).unwrap();
        assert_eq!(cost.host_prepare_bytes, layout.byte_len());
        assert_eq!(cost.gpu_upload_bytes, 9 * 256);
    }

    #[test]
    fn rejects_texture_mip_too_large_for_wgpu_upload_slice() {
        let layout = TextureLayout::new(32_768, 32_768).unwrap();
        let tail = layout.tail(0).unwrap();
        let read = Vfs::range_read_memory_bound(tail.range.clone(), layout.byte_len()).unwrap();
        assert_eq!(texture(&tail, read, TextureRowPitch(256)), None);
    }

    #[test]
    fn rigid_mesh_counts_decode_overlap_and_metadata_upload() {
        let asset = MeshAsset {
            tangents: false,
            id: String::new(),
            key: String::new(),
            bounds: Bounds {
                min: [0.; 3],
                max: [1.; 3],
            },
            lods: vec![MeshLod {
                vertices: 3,
                indices: 3,
                error: 0.,
            }],
            skin: None,
        };
        let read = Vfs::range_read_memory_bound(asset.range(0).unwrap(), asset.byte_len().unwrap())
            .unwrap();
        let cost = mesh(&asset, 0, read, false).unwrap();
        assert_eq!(cost.host_read_peak_bytes, 2 * (96 + 12) + 96);
        assert_eq!(cost.host_prepare_bytes, 96 + 12);
        assert_eq!(
            cost.gpu_upload_bytes,
            96 + 12 + size_of::<MeshMetadata>() as u64 + 4
        );
        assert_eq!(cost.host_retained_bytes, 0);
    }
}
