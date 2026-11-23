//! Current displaced terrain source membership for an ordinary shadow batch.
use crate::{
    DrawPrepass, DrawShadowMesh, MeshInputUniform, MeshUniform, PlanarSurfaceSource,
    PreparedMaterial, PrepassVertexShader, RenderMaterialInstances, RenderMeshInstances, Shadow,
    get_mesh_instance_world_from_local,
};
use bevy_asset::{AssetId, UntypedAssetId};
use bevy_ecs::prelude::World;
use bevy_material::AlphaMode;
use bevy_mesh::Mesh;
use bevy_render::{
    batching::gpu_preprocessing::BatchedInstanceBuffers,
    erased_render_asset::ErasedRenderAssets,
    material_bind_groups::MaterialBindGroupAllocators,
    mesh::{RenderMesh, RenderMeshBufferInfo, allocator::MeshAllocator},
    render_asset::RenderAssets,
    render_phase::{DrawFunctions, PhaseItem, PhaseItemExtraIndex},
    render_resource::{
        BindGroupId, CompareFunction, PipelineCache, RenderPipelineId, TextureFormat, TextureViewId,
    },
    sync_world::MainEntity,
    texture::GpuImage,
};
use std::sync::Arc;

#[derive(Clone)]
pub struct TerrainDepthMember {
    source: Arc<PlanarSurfaceSource>,
    entity: MainEntity,
    material: UntypedAssetId,
    mesh: AssetId<Mesh>,
    binding: BindGroupId,
    sample: TextureViewId,
    pipeline: RenderPipelineId,
    affine: [u32; 12],
    indices: u32,
}

impl PartialEq for TerrainDepthMember {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.source, &other.source)
            && self.entity == other.entity
            && self.material == other.material
            && self.mesh == other.mesh
            && self.binding == other.binding
            && self.sample == other.sample
            && self.pipeline == other.pipeline
            && self.affine == other.affine
            && self.indices == other.indices
    }
}

impl TerrainDepthMember {
    pub fn indices(&self) -> u32 {
        self.indices
    }

    pub fn current(world: &World, item: &Shadow, entity: MainEntity) -> Option<Self> {
        if !matches!(item.extra_index(), PhaseItemExtraIndex::None)
            || world
                .get_resource::<DrawFunctions<Shadow>>()?
                .read()
                .get_id::<DrawPrepass<DrawShadowMesh>>()?
                != item.draw_function()
        {
            return None;
        }
        let instances = world.get_resource::<RenderMeshInstances>()?;
        let instance = instances.render_mesh_queue_data(entity)?;
        let mesh = instance.mesh_asset_id();
        let material = world
            .get_resource::<RenderMaterialInstances>()?
            .mesh_material(entity)?;
        let prepared = world
            .get_resource::<ErasedRenderAssets<PreparedMaterial>>()?
            .get(material)?;
        let source = prepared.planar_surface.as_ref()?;
        let (samples, sample_slot, shader_def) = source.samples(mesh, material)?;
        let allocator = world.get_resource::<MeshAllocator>()?;
        let geometry = world
            .get_resource::<RenderAssets<RenderMesh>>()?
            .get(mesh)?;
        let RenderMeshBufferInfo::Indexed { count: indices, .. } = geometry.buffer_info else {
            return None;
        };
        if item.bin_key.asset_id != mesh.untyped()
            || allocator.mesh_slabs(&mesh) != Some(item.batch_set_key.slabs)
            || allocator.mesh_vertex_slice(&mesh).is_none()
            || allocator.mesh_index_slice(&mesh).is_none()
            || prepared.properties.alpha_mode != AlphaMode::Opaque
            || prepared.properties.bindless
            || item.batch_set_key.material_bind_group_index != Some(prepared.binding.group.0)
        {
            return None;
        }
        let images = world.get_resource::<RenderAssets<GpuImage>>()?;
        let image = images.get(samples)?;
        let allocators = world.get_resource::<MaterialBindGroupAllocators>()?;
        let groups = allocators.get(&material.type_id())?;
        let sample = groups.prepared_texture_view_2d(prepared.binding, sample_slot)?;
        if sample != image.texture_view.id()
            || !image.had_data
            || image.texture_descriptor.format != TextureFormat::Rgba32Uint
            || image.texture_descriptor.size.width != geometry.vertex_count
            || image.texture_descriptor.size.depth_or_array_layers != 1
        {
            return None;
        }
        let pipelines = world.get_resource::<PipelineCache>()?;
        let id = item.batch_set_key.pipeline;
        let pipeline = pipelines.get_render_pipeline(id)?.id();
        let descriptor = pipelines.get_render_pipeline_descriptor(id);
        if descriptor.vertex.shader != prepared.properties.get_shader(PrepassVertexShader)?
            || !descriptor.vertex.shader_defs.contains(&shader_def.into())
            || !descriptor.depth_stencil.as_ref().is_some_and(|depth| {
                depth.depth_compare == Some(CompareFunction::GreaterEqual)
                    && depth.depth_write_enabled == Some(true)
            })
        {
            return None;
        }
        let input = instance.current_uniform_index;
        let buffers = world.get_resource::<BatchedInstanceBuffers<MeshUniform, MeshInputUniform>>();
        if matches!(instances, RenderMeshInstances::GpuBuilding(_))
            && buffers?.current_input_buffer.get(input.0).is_none()
        {
            return None;
        }
        let affine =
            get_mesh_instance_world_from_local(entity, input, instances, buffers).to_cols_array();
        if affine.iter().any(|value| !value.is_finite()) {
            return None;
        }
        Some(Self {
            source: source.clone(),
            entity,
            material,
            mesh,
            binding: groups.get(prepared.binding.group)?.bind_group()?.id(),
            sample,
            pipeline,
            affine: affine.map(f32::to_bits),
            indices,
        })
    }
}
