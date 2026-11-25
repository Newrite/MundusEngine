//! Read-only receipt for the prepared stock alpha-mask shadow command.
use super::*;
use crate::{DrawPrepass, PrepassViewBindGroup, ShadowOverlayView};
use bevy_asset::AssetId;
use bevy_image::Image;
use bevy_render::{
    camera::MipBias,
    erased_render_asset::ErasedRenderAssets,
    material_bind_groups::{MaterialBindGroupAllocator, MaterialBindGroupAllocators},
    render_phase::{DrawFunctionId, DrawFunctions, PreparedBinnedItemKind},
    view::ViewUniformOffset,
};
use core::ops::Range;

/// Physical preparation of a rigid direct draw using the stock mask shader.
/// This records the prepared inputs. Atlas coverage and GPU completion are
/// independent of the receipt.
#[derive(Clone, Debug)]
pub struct PreparedMaskedShadowDraw {
    pub entity: MainEntity,
    pub render_entity: Entity,
    pub mesh: AssetId<Mesh>,
    pub effective_mesh: AssetId<Mesh>,
    pub material: AssetId<StandardMaterial>,
    pub material_binding: BindGroupId,
    pub material_slot: u32,
    pub image: AssetId<Image>,
    pub texture_view: TextureViewId,
    pub sampler: SamplerId,
    pub cutoff_bits: u32,
    pub view_binding: BindGroupId,
    pub view_uniform_offset: u32,
    pub command: DrawFunctionId,
    pub stock_pipeline: CachedRenderPipelineId,
    pub selected_pipeline: CachedRenderPipelineId,
    pub pipeline: RenderPipelineId,
    pub front_face: FrontFace,
    pub cull_mode: Option<Face>,
    pub unclipped_depth: bool,
    pub emulated_unclipped_depth: bool,
    pub model_binding: BindGroupId,
    pub instances: Range<u32>,
    pub vertex_buffer: BufferId,
    pub vertex_offset: u64,
    pub vertex_count: u32,
    pub vertex_stride: u64,
    pub position_offset: u64,
    pub uv_offset: u64,
    pub index_buffer: BufferId,
    pub index_format: IndexFormat,
    pub indices: Range<u32>,
}

impl PreparedMaskedShadowDraw {
    /// Read a phase item after renderer and shadow override preparation. The
    /// supported alpha shader inputs are opacity 1, UV0, identity UV transform
    /// and zero shadow-view mip bias.
    pub fn resolved(
        world: &World,
        view: &ShadowOverlayView,
        item: &Shadow,
        kind: PreparedBinnedItemKind,
    ) -> Option<Self> {
        if kind != PreparedBinnedItemKind::Unbatchable
            || item.batch_range().len() != 1
            || !matches!(item.extra_index(), PhaseItemExtraIndex::None)
            || ShadowOverlayView::current(world, view.view).as_ref() != Some(view)
            || world.get::<NoIndirectDrawing>(view.view).is_none()
            || world.get::<MotionVectorPrepass>(view.view).is_some()
            || world
                .get::<MipBias>(view.view)
                .is_some_and(|bias| bias.0 != 0.)
        {
            return None;
        }
        let view_binding = world
            .get_resource::<PrepassViewBindGroup>()?
            .no_motion_vectors
            .as_ref()?;
        let view_uniform_offset = world.get::<ViewUniformOffset>(view.view)?.offset;
        let key = &item.batch_set_key;
        let command = world
            .get_resource::<DrawFunctions<Shadow>>()?
            .read()
            .get_id::<DrawPrepass<DrawShadowMesh>>()?;
        if key.draw_function != command {
            return None;
        }
        let pipelines = world.get_resource::<PipelineCache>()?;
        let stock_pipeline = pipelines.get_render_pipeline(key.pipeline)?;
        let stock_descriptor = pipelines.get_render_pipeline_descriptor(key.pipeline);
        if !PairedShadowCards::stock_mask_pipeline(stock_descriptor) {
            return None;
        }
        let support = world.get_resource::<GpuPreprocessingSupport>()?;
        if world
            .get_resource::<PreprocessPipelines>()
            .is_some_and(|preprocess| {
                world.get::<PreprocessBindGroups>(view.view).is_none()
                    || !preprocess.pipelines_are_loaded(pipelines, support)
            })
        {
            return None;
        }

        let entity = item.main_entity();
        let mesh = world
            .get_resource::<RenderMeshInstances>()?
            .mesh_asset_id(entity)?;
        if item.bin_key.asset_id != mesh.untyped() {
            return None;
        }
        let models = world.get_resource::<StaticMeshInstanceBuffers>()?;
        let StaticInstanceDraw::Ready(model, instances) = models.draw(item, Some(mesh)) else {
            return None;
        };
        let source = models.depth_source(entity)?;
        if instances.is_empty() || instances.len() != source.members as usize {
            return None;
        }
        let materials = world.get_resource::<RenderMaterialInstances>()?;
        let material = materials.mesh_material(entity)?;
        if material != source.material.untyped() {
            return None;
        }
        let prepared = world.get_resource::<ErasedRenderAssets<PreparedMaterial>>()?;
        let material = prepared.get(material)?;
        let mask = material.standard_shadow_mask()?;
        let allocators = world.get_resource::<MaterialBindGroupAllocators>()?;
        let allocated = allocators.get(&TypeId::of::<StandardMaterial>())?;
        if key.material_bind_group_index != Some(material.binding.group.0)
            || models.bound_material_slot(entity)? != material.binding.slot
            || (matches!(allocated, MaterialBindGroupAllocator::Bindless(_))
                != stock_descriptor
                    .vertex
                    .shader_defs
                    .contains(&"BINDLESS".into()))
        {
            return None;
        }
        let material_binding = allocated.get(material.binding.group)?.bind_group()?.id();
        let (texture_view, sampler) = material.standard_base_color_binding(allocators)?;

        let meshes = world.get_resource::<RenderAssets<RenderMesh>>()?;
        let allocator = world.get_resource::<MeshAllocator>()?;
        let geometry = DrawShadowMesh::geometry_override(
            item,
            view.view,
            mesh,
            world.get_resource::<StaticMeshShadowLods>(),
            world.get_resource::<PairedShadowCards>(),
            None,
            materials,
            prepared,
            meshes,
            allocator,
            pipelines,
        )
        .or_else(|| ShadowDrawGeometry::get(mesh, meshes, allocator))?;
        let indexed = geometry.prepared_indexed()?;
        let (selected_pipeline, pipeline) = indexed
            .paired_pipeline
            .unwrap_or((key.pipeline, stock_pipeline.id()));
        let descriptor = pipelines.get_render_pipeline_descriptor(selected_pipeline);
        let (position_offset, uv_offset) = mask_vertex_offsets(indexed.mesh, descriptor)?;
        let vertex_stride = indexed.mesh.layout.0.layout().array_stride;
        let (vertex_offset, vertices) =
            static_instances::local_vertex_stream(indexed.vertex.range.clone(), vertex_stride);
        if indexed.indices.is_empty()
            || !indexed.indices.len().is_multiple_of(3)
            || indexed.mesh.vertex_count as usize > vertices.len()
            || descriptor.primitive.cull_mode
                != indexed.paired_pipeline.is_none().then_some(Face::Back)
            || !supported_raster(descriptor)
        {
            return None;
        }
        Some(Self {
            entity,
            render_entity: item.entity(),
            mesh,
            effective_mesh: geometry.id,
            material: source.material,
            material_binding,
            material_slot: material.binding.slot.0,
            image: mask.image,
            texture_view,
            sampler,
            cutoff_bits: mask.cutoff_bits,
            view_binding: view_binding.id(),
            view_uniform_offset,
            command,
            stock_pipeline: key.pipeline,
            selected_pipeline,
            pipeline,
            front_face: descriptor.primitive.front_face,
            cull_mode: descriptor.primitive.cull_mode,
            unclipped_depth: descriptor.primitive.unclipped_depth,
            emulated_unclipped_depth: descriptor
                .vertex
                .shader_defs
                .contains(&"UNCLIPPED_DEPTH_ORTHO_EMULATION".into()),
            model_binding: model.id(),
            instances,
            vertex_buffer: indexed.vertex.buffer.id(),
            vertex_offset,
            vertex_count: indexed.mesh.vertex_count,
            vertex_stride,
            position_offset,
            uv_offset,
            index_buffer: indexed.index_buffer,
            index_format: indexed.index_format,
            indices: indexed.indices,
        })
    }
}

pub(crate) fn mask_vertex_offsets(
    mesh: &RenderMesh,
    descriptor: &RenderPipelineDescriptor,
) -> Option<(u64, u64)> {
    let fragment = descriptor.fragment.as_ref()?;
    let defs = &fragment.shader_defs;
    let layout = &mesh.layout.0;
    let [buffer] = descriptor.vertex.buffers.as_slice() else {
        return None;
    };
    if mesh.has_morph_targets()
        || layout.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
        || layout.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
        || !layout.get_attribute_compression().is_empty()
        || !defs.contains(&"VERTEX_UVS_A".into())
        || defs.contains(&"STANDARD_MATERIAL_BASE_COLOR_UV_B".into())
        || buffer.array_stride != layout.layout().array_stride
        || buffer.step_mode != VertexStepMode::Vertex
    {
        return None;
    }
    let layout = layout
        .get_layout(&[
            Mesh::ATTRIBUTE_POSITION.at_shader_location(0),
            Mesh::ATTRIBUTE_UV_0.at_shader_location(1),
        ])
        .ok()?;
    let [position, uv] = layout.attributes.as_slice() else {
        return None;
    };
    (position.format == VertexFormat::Float32x3
        && uv.format == VertexFormat::Float32x2
        && buffer.attributes.contains(position)
        && buffer.attributes.contains(uv))
    .then_some((position.offset, uv.offset))
}

pub(crate) fn supported_raster(descriptor: &RenderPipelineDescriptor) -> bool {
    descriptor.primitive.topology == PrimitiveTopology::TriangleList
        && descriptor.primitive.front_face == FrontFace::Ccw
        && descriptor.primitive.polygon_mode == PolygonMode::Fill
        && !descriptor.primitive.conservative
        && descriptor.multisample == MultisampleState::default()
        && descriptor.depth_stencil.as_ref().is_some_and(|depth| {
            depth.format == crate::CORE_3D_SHADOW_MAP_FORMAT
                && depth.depth_write_enabled == Some(true)
                && depth.depth_compare == Some(CompareFunction::GreaterEqual)
                && depth.bias.constant == 0
                && depth.bias.slope_scale == 0.
                && depth.bias.clamp == 0.
        })
}
