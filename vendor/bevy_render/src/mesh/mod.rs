pub mod allocator;
#[cfg(feature = "morph")]
pub mod morph;

use crate::{
    mesh::allocator::{ElementClass, MeshAllocationKey, MeshAllocator, MeshSlabId},
    render_asset::{
        prepare_assets, AssetExtractionError, PrepareAssetError, RenderAsset, RenderAssetPlugin,
        RenderAssets,
    },
    render_resource::Buffer,
    renderer::{RenderDevice, RenderQueue},
    texture::GpuImage,
    Render, RenderApp, RenderSystems,
};
use allocator::MeshAllocatorPlugin;
use bevy_app::{App, Plugin};
use bevy_asset::{AssetId, Assets, Handle, RenderAssetUsages};
use bevy_camera::primitives::{Aabb, MeshAabb};
use bevy_ecs::{
    prelude::*,
    system::{
        lifetimeless::{SRes, SResMut},
        SystemParamItem,
    },
};
use bevy_encase_derive::ShaderType;
pub use bevy_mesh::*;
use bevy_shader::load_shader_library;
use bytemuck::{Pod, Zeroable};
use core::num::NonZeroU64;
use glam::{Vec3, Vec4};
use wgpu::IndexFormat;

#[cfg(feature = "morph")]
use crate::mesh::morph::RenderMorphTargetAllocator;

/// Makes sure that [`Mesh`]es are extracted and prepared for the GPU.
/// Does *not* add the [`Mesh`] as an asset. Use [`MeshPlugin`] for that.
pub struct MeshRenderAssetPlugin;

impl Plugin for MeshRenderAssetPlugin {
    fn build(&self, app: &mut App) {
        load_shader_library!(app, "metadata_types.wesl");

        app
            // 'Mesh' must be prepared after 'Image' as meshes rely on the morph target image being ready
            .add_plugins(RenderAssetPlugin::<RenderMesh, GpuImage>::default())
            .add_plugins(MeshAllocatorPlugin);

        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app
            .init_resource::<MeshVertexBufferLayouts>()
            .add_systems(
                Render,
                prepare_mesh_metadata_fallback_buffer
                    .in_set(RenderSystems::PrepareAssets)
                    .after(prepare_assets::<RenderMesh>),
            );
    }

    fn finish(&self, app: &mut App) {
        let mut mesh_assets = app.world_mut().resource_mut::<Assets<Mesh>>();
        let handle = mesh_assets.add({
            let mut mesh = Mesh::new(PrimitiveTopology::PointList, RenderAssetUsages::all())
                .with_inserted_attribute(
                    Mesh::ATTRIBUTE_POSITION,
                    VertexAttributeValues::Float32x3(vec![[0.0; 3]]),
                )
                .with_inserted_indices(Indices::U16(vec![0]));
            mesh.compress_positions().unwrap();
            mesh
        });

        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app.insert_resource(MeshMetadataFallbackMesh(handle));

        #[cfg(feature = "morph")]
        crate::GpuResourceAppExt::init_gpu_resource::<RenderMorphTargetAllocator>(render_app);
    }
}

#[derive(Resource)]
pub struct MeshMetadataFallbackMesh(pub Handle<Mesh>);

/// Metadata slab ID and buffer of [`MeshMetadataFallbackMesh`],
/// used to fill bind group for mesh without metadata.
#[derive(Resource)]
pub struct MeshMetadataFallbackBuffer {
    pub slab_id: MeshSlabId,
    pub buffer: Buffer,
}

pub fn prepare_mesh_metadata_fallback_buffer(
    mut commands: Commands,
    mesh_allocator: Res<MeshAllocator>,
    metadata_fallback_mesh: Res<MeshMetadataFallbackMesh>,
) {
    let slab_id = mesh_allocator
        .key_to_slab
        .get(&MeshAllocationKey::new(
            metadata_fallback_mesh.0.id(),
            ElementClass::Metadata,
        ))
        .cloned()
        .unwrap();
    let buffer = mesh_allocator.buffer_for_slab(slab_id).unwrap().clone();
    commands.insert_resource(MeshMetadataFallbackBuffer { slab_id, buffer });
}

/// Per-mesh metadata, stored in [`crate::mesh::allocator::MeshAllocator`].
/// Currently this is used to decompress vertex.
#[derive(Default, Pod, Zeroable, Clone, Copy, Debug, ShaderType)]
#[repr(C)]
pub struct MeshMetadata {
    // AABB for decompressing positions.
    pub aabb_center: Vec3,

    pub pad1: u32,
    // AABB for decompressing positions.
    pub aabb_half_extents: Vec3,
    pub pad2: u32,
    // UV channels range for decompressing UVs coordinates.
    pub uv_channels_min_and_extents: [Vec4; 2],
}

/// The render world representation of a [`Mesh`].
#[derive(Debug, Clone)]
pub struct RenderMesh {
    /// The number of vertices in the mesh.
    pub vertex_count: u32,

    /// The 3D center of the mesh in model space.
    pub aabb_center: Vec3,

    /// Local bounds carried by the prepared vertex representation.
    pub aabb: Option<Aabb>,

    uploaded_bounds: Option<UploadedPositionBounds>,

    /// Information about the mesh data buffers, including whether the mesh uses
    /// indices or not.
    pub buffer_info: RenderMeshBufferInfo,

    /// Precomputed pipeline key bits for this mesh.
    pub key_bits: BaseMeshPipelineKey,

    /// A reference to the vertex buffer layout.
    ///
    /// Combined with [`RenderMesh::buffer_info`], this specifies the complete
    /// layout of the buffers associated with this mesh.
    pub layout: MeshVertexBufferLayoutRef,
}

#[derive(Clone, Copy, Debug)]
struct UploadedPositionBounds {
    generation: NonZeroU64,
    retained_cpu: bool,
    min: Vec3,
    max: Vec3,
}

/// Requests source-verified position bounds when preparing retained CPU meshes with raw positions.
/// Install before preparation. Streamed assets with precomputed bounds take their usual fast path.
#[derive(Resource)]
pub struct TrackUploadedPositionBounds;

/// Certifies rigid raw positions for diagnostic captures, including render-only uploads.
#[derive(Resource)]
pub struct TrackDiagnosticPositionBounds;

impl RenderAssets<RenderMesh> {
    /// Local-space extrema of the rigid vertex positions in this mesh's current upload.
    /// Every source index is in range. Unverified source bounds and externally writable
    /// backing cannot certify a footprint.
    pub fn uploaded_position_bounds(
        &self,
        mesh: AssetId<Mesh>,
        allocator: &MeshAllocator,
    ) -> Option<(Vec3, Vec3)> {
        // This collection is drained on device recovery. A retained RenderMesh clone cannot
        // supply old bounds when a replacement allocator restarts its generation counter.
        let bounds = self.get(mesh)?.uploaded_bounds.filter(|bounds| bounds.retained_cpu)?;
        bounds.for_upload(allocator.mesh_content_generation(mesh)?)
    }

    /// The diagnostic proof includes render-only source uploads with verified positions and indices.
    pub fn diagnostic_uploaded_position_bounds(
        &self,
        mesh: AssetId<Mesh>,
        allocator: &MeshAllocator,
    ) -> Option<(Vec3, Vec3)> {
        self.get(mesh)?.uploaded_bounds?.for_upload(allocator.mesh_content_generation(mesh)?)
    }
}

impl UploadedPositionBounds {
    fn for_upload(self, generation: u64) -> Option<(Vec3, Vec3)> {
        (self.generation.get() == generation).then_some((self.min, self.max))
    }
}

fn prepare_position_bounds(
    mesh: &Mesh,
    vertex_count: usize,
    generation: Option<NonZeroU64>,
    capture_render_only: bool,
) -> (Option<Aabb>, Option<UploadedPositionBounds>) {
    // Preserve sorting's fast precomputed-box path. The transferred box does not witness the
    // index domain, and a retained CPU mesh may carry a user-supplied box.
    let retained_cpu = mesh.asset_usage.contains(RenderAssetUsages::MAIN_WORLD);
    let Some(generation) = generation.filter(|_| {
        (retained_cpu || capture_render_only) && mesh.final_aabb.is_none()
    }) else {
        return (mesh.get_aabb(), None);
    };
    let Ok(VertexAttributeValues::Float32x3(positions)) =
        mesh.try_attribute(Mesh::ATTRIBUTE_POSITION)
    else {
        return (None, None);
    };
    let mut finite = true;
    let Some((min, max)) = Aabb::enclosing_extents(positions.iter().map(|p| {
        let point = Vec3::from_array(*p);
        finite &= point.is_finite();
        point
    })) else {
        return (None, None);
    };
    // The draw binds its shared vertex slab. An out-of-range index can reach another mesh.
    let bounds = (finite
        && positions.len() == vertex_count
        && mesh
            .indices()
            .is_none_or(|indices| indices.iter().all(|i| i < vertex_count)))
    .then_some(UploadedPositionBounds {
        min,
        max,
        generation,
        retained_cpu,
    });
    (Some(Aabb::from_min_max(min, max)), bounds)
}

impl RenderMesh {
    /// Returns the primitive topology of this mesh (triangles, triangle strips,
    /// etc.)
    #[inline]
    pub fn primitive_topology(&self) -> PrimitiveTopology {
        self.key_bits.primitive_topology()
    }

    /// Returns true if this mesh uses an index buffer or false otherwise.
    #[inline]
    pub fn indexed(&self) -> bool {
        matches!(self.buffer_info, RenderMeshBufferInfo::Indexed { .. })
    }

    #[inline]
    pub fn index_format(&self) -> Option<IndexFormat> {
        match self.buffer_info {
            RenderMeshBufferInfo::Indexed { index_format, .. } => Some(index_format),
            RenderMeshBufferInfo::NonIndexed => None,
        }
    }

    #[inline]
    pub fn has_morph_targets(&self) -> bool {
        self.key_bits.contains(BaseMeshPipelineKey::MORPH_TARGETS)
    }
}

/// The index/vertex buffer info of a [`RenderMesh`].
#[derive(Debug, Clone)]
pub enum RenderMeshBufferInfo {
    Indexed {
        count: u32,
        index_format: IndexFormat,
    },
    NonIndexed,
}

impl RenderAsset for RenderMesh {
    type SourceAsset = Mesh;

    #[cfg(not(feature = "morph"))]
    type Param = (
        SRes<RenderDevice>,
        SRes<RenderQueue>,
        SResMut<MeshVertexBufferLayouts>,
        SRes<MeshAllocator>,
        Option<SRes<TrackUploadedPositionBounds>>,
        Option<SRes<TrackDiagnosticPositionBounds>>,
        (),
    );
    #[cfg(feature = "morph")]
    type Param = (
        SRes<RenderDevice>,
        SRes<RenderQueue>,
        SResMut<MeshVertexBufferLayouts>,
        SRes<MeshAllocator>,
        Option<SRes<TrackUploadedPositionBounds>>,
        Option<SRes<TrackDiagnosticPositionBounds>>,
        SResMut<RenderMorphTargetAllocator>,
    );

    #[inline]
    fn asset_usage(mesh: &Self::SourceAsset) -> RenderAssetUsages {
        mesh.asset_usage
    }

    fn take_gpu_data(
        source: &mut Self::SourceAsset,
        _previous_gpu_asset: Option<&Self>,
    ) -> Result<Self::SourceAsset, AssetExtractionError> {
        source
            .take_gpu_data()
            .map_err(|_| AssetExtractionError::AlreadyExtracted)
    }

    fn byte_len(mesh: &Self::SourceAsset) -> Option<usize> {
        let mut vertex_size = 0;
        for attribute_data in mesh.attributes() {
            let vertex_format = attribute_data.0.format;
            vertex_size += vertex_format.size() as usize;
        }

        let vertex_count = mesh.count_vertices();
        let index_bytes = mesh.get_index_buffer_bytes().map(<[_]>::len).unwrap_or(0);
        Some(vertex_size * vertex_count + index_bytes)
    }

    /// Converts the extracted mesh into a [`RenderMesh`].
    fn prepare_asset(
        mesh: Self::SourceAsset,
        mesh_id: AssetId<Self::SourceAsset>,
        (
            _render_device,
            _render_queue,
            mesh_vertex_buffer_layouts,
            mesh_allocator,
            track_bounds,
            track_diagnostic_bounds,
            _render_morph_targets_allocator,
        ): &mut SystemParamItem<Self::Param>,
        _: Option<&Self>,
    ) -> Result<Self, PrepareAssetError<Self::SourceAsset>> {
        let (buffer_info, index_format) = match mesh.indices() {
            Some(indices) => (
                RenderMeshBufferInfo::Indexed {
                    count: indices.len() as u32,
                    index_format: indices.into(),
                },
                Some(indices.into()),
            ),
            None => (RenderMeshBufferInfo::NonIndexed, None),
        };

        let mesh_vertex_buffer_layout =
            mesh.get_mesh_vertex_buffer_layout(mesh_vertex_buffer_layouts);

        let key_bits = BaseMeshPipelineKey::from_primitive_topology_and_strip_index(
            mesh.primitive_topology(),
            index_format,
        );
        #[cfg(feature = "morph")]
        let key_bits = if mesh.morph_targets().is_some() {
            key_bits | BaseMeshPipelineKey::MORPH_TARGETS
        } else {
            key_bits
        };

        // Place the morph displacements in an image if necessary.
        #[cfg(feature = "morph")]
        if let Some(morph_targets) = mesh.morph_targets() {
            _render_morph_targets_allocator.allocate(
                _render_device,
                _render_queue,
                mesh_id,
                morph_targets,
                mesh.count_vertices(),
            );
        }

        let vertex_count = mesh.count_vertices();
        let capture_render_only = track_diagnostic_bounds.is_some();
        let generation = (capture_render_only || track_bounds.is_some())
            .then(|| NonZeroU64::new(mesh_allocator.mesh_content_generation(mesh_id)?))
            .flatten();
        let (aabb, uploaded_bounds) = prepare_position_bounds(&mesh, vertex_count, generation, capture_render_only);
        let aabb_center = aabb.map_or(Vec3::ZERO, |bounds| bounds.center.into());
        Ok(RenderMesh {
            vertex_count: vertex_count as u32,
            aabb_center,
            aabb,
            uploaded_bounds,
            buffer_info,
            key_bits,
            layout: mesh_vertex_buffer_layout,
        })
    }

    fn unload_asset(
        _mesh_id: AssetId<Self::SourceAsset>,
        (_, _, _, _, _, _, _render_morph_targets_allocator): &mut SystemParamItem<Self::Param>,
    ) {
        // Free the morph target images if necessary.
        #[cfg(feature = "morph")]
        _render_morph_targets_allocator.free(_mesh_id);
    }
}

#[cfg(test)]
mod position_bounds_tests {
    use super::*;

    fn source() -> Mesh {
        Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        )
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![[0.125, -7., 3.], [1e12, 5., 1.], [16., 4., 9.]],
        )
    }

    #[test]
    fn exact_extrema_follow_the_upload_and_check_both_index_widths() {
        let generation = NonZeroU64::new(7);
        let min = Vec3::new(0.125, -7., 1.);
        let max = Vec3::new(1e12, 5., 9.);
        for indices in [
            None,
            Some(Indices::U16(vec![0, 2, 1])),
            Some(Indices::U32(vec![1, 0, 2])),
        ] {
            let mut mesh = source();
            if let Some(indices) = indices {
                mesh.insert_indices(indices);
            }
            let (center, receipt) =
                prepare_position_bounds(&mesh, mesh.count_vertices(), generation, false);
            assert_eq!(center.unwrap().center, mesh.get_aabb().unwrap().center);
            let receipt = receipt.unwrap();
            assert_eq!(receipt.for_upload(7), Some((min, max)));
            assert!(receipt.for_upload(8).is_none());
            assert!(
                prepare_position_bounds(&mesh, mesh.count_vertices(), None, false)
                    .1
                    .is_none()
            );
        }
        for indices in [
            Indices::U16(vec![0, 3, 1]),
            Indices::U32(vec![0, u32::MAX, 2]),
        ] {
            let mesh = source().with_inserted_indices(indices);
            assert!(
                prepare_position_bounds(&mesh, mesh.count_vertices(), generation, false)
                    .1
                    .is_none()
            );
        }
        let mut mesh = source();
        mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0., 0., 1.]; 2]);
        assert!(
            prepare_position_bounds(&mesh, mesh.count_vertices(), generation, false)
                .1
                .is_none()
        );
    }

    #[test]
    fn diagnostic_render_only_upload_keeps_mixed_local_ineligible() {
        let generation = NonZeroU64::new(7);
        let mut mesh = source().with_inserted_indices(Indices::U32(vec![0, 1, 2]));
        mesh.asset_usage = RenderAssetUsages::RENDER_WORLD;
        let transferred = mesh.take_gpu_data().unwrap();
        let (_, receipt) = prepare_position_bounds(&transferred, 3, generation, true);
        let receipt = receipt.expect("raw render-only upload can certify diagnostics bounds");
        assert!(!receipt.retained_cpu);
        assert!(receipt.for_upload(7).is_some());
        assert!(receipt.for_upload(8).is_none());
        assert!(prepare_position_bounds(&transferred, 3, generation, false).1.is_none());
    }

    #[test]
    fn precomputed_and_invalid_sources_preserve_sorting_without_certifying_the_slab() {
        let generation = NonZeroU64::new(7);
        let mut mesh = source();
        mesh.final_aabb = Some(bevy_shape::Aabb3d::new(Vec3::splat(42.), Vec3::ONE));
        assert_eq!(
            Vec3::from(prepare_position_bounds(&mesh, 3, generation, false).0.unwrap().center),
            Vec3::splat(42.)
        );
        assert!(prepare_position_bounds(&mesh, 3, generation, false).1.is_none());
        mesh.asset_usage = RenderAssetUsages::RENDER_WORLD;
        let transferred = mesh.take_gpu_data().unwrap();
        let (center, receipt) = prepare_position_bounds(&transferred, 3, generation, false);
        assert_ne!(Vec3::from(center.unwrap().center), Vec3::splat(42.));
        assert!(receipt.is_none());

        let mut mesh = source();
        mesh.insert_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![[0.; 3], [f32::NAN; 3], [1.; 3]],
        );
        assert!(prepare_position_bounds(&mesh, 3, generation, false).1.is_none());
        let mut compressed = source();
        compressed.compress_positions().unwrap();
        assert!(
            prepare_position_bounds(&compressed, 3, generation, false)
                .1
                .is_none()
        );
    }
}
