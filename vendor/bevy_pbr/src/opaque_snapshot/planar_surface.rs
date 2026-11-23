//! Source ownership for opt-in material bounds used by the planar receiver proof.
use crate::{MaterialFragmentShader, MaterialVertexShader, PreparedMaterial};
use bevy_asset::{AssetId, UntypedAssetId};
use bevy_camera::primitives::Aabb;
use bevy_ecs::{prelude::Res, system::SystemParam};
use bevy_image::Image;
use bevy_material::{AlphaMode, OpaqueRendererMethod};
use bevy_mesh::Mesh;
use bevy_render::{
    erased_render_asset::ErasedRenderAssets,
    material_bind_groups::MaterialBindGroupAllocators,
    mesh::{RenderMesh, allocator::MeshAllocator},
    render_asset::RenderAssets,
    render_resource::{CachedRenderPipelineId, PipelineCache, TextureFormat},
    texture::GpuImage,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Bounds derived by the owner of an immutable displaced surface. The revision
/// flags track topology, page and shader changes. The publisher revokes each flag
/// before extracting a change. The shader reads shadows at its bounded position.
#[derive(Debug)]
pub struct PlanarSurfaceSource {
    bounds: Aabb,
    mesh: AssetId<Mesh>,
    material: UntypedAssetId,
    samples: AssetId<Image>,
    sample_binding: u32,
    shader_def: &'static str,
    revoked: [Arc<AtomicBool>; 3],
}

impl PlanarSurfaceSource {
    pub fn new(
        bounds: Aabb,
        mesh: AssetId<Mesh>,
        material: UntypedAssetId,
        samples: AssetId<Image>,
        sample_binding: u32,
        shader_def: &'static str,
        revoked: [Arc<AtomicBool>; 3],
    ) -> Self {
        Self {
            bounds,
            mesh,
            material,
            samples,
            sample_binding,
            shader_def,
            revoked,
        }
    }

    pub(crate) fn samples(
        &self,
        mesh: AssetId<Mesh>,
        material: UntypedAssetId,
    ) -> Option<(AssetId<Image>, u32, &'static str)> {
        (self.valid() && self.mesh == mesh && self.material == material)
            .then_some((self.samples, self.sample_binding, self.shader_def))
    }

    fn valid(&self) -> bool {
        self.revoked
            .iter()
            .all(|revoked| !revoked.load(Ordering::Acquire))
    }
}

#[derive(SystemParam)]
pub(super) struct PreparedSurfaces<'w> {
    materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    meshes: Res<'w, RenderAssets<RenderMesh>>,
    allocator: Res<'w, MeshAllocator>,
    images: Res<'w, RenderAssets<GpuImage>>,
    bind_groups: Res<'w, MaterialBindGroupAllocators>,
    pipelines: Res<'w, PipelineCache>,
}

impl PreparedSurfaces<'_> {
    pub(super) fn bounds(
        &self,
        mesh: AssetId<Mesh>,
        material: UntypedAssetId,
        pipeline: CachedRenderPipelineId,
        group: u32,
    ) -> Option<Aabb> {
        let prepared = self.materials.get(material)?;
        let source = prepared.planar_surface.as_ref()?;
        if !source.valid()
            || source.mesh != mesh
            || source.material != material
            || prepared.properties.alpha_mode != AlphaMode::Opaque
            || prepared.properties.render_method != OpaqueRendererMethod::Forward
            || prepared.properties.reads_view_transmission_texture
            || prepared.properties.bindless
            || prepared.binding.group.0 != group
        {
            return None;
        }
        let render_mesh = self.meshes.get(mesh)?;
        self.allocator.content_generation()?;
        self.allocator.mesh_vertex_slice(&mesh)?;
        self.allocator.mesh_index_slice(&mesh)?;
        let samples = self.images.get(source.samples)?;
        let size = samples.texture_descriptor.size;
        let binding = self
            .bind_groups
            .get(&material.type_id())?
            .prepared_texture_view_2d(prepared.binding, source.sample_binding)?;
        if !render_mesh.indexed()
            || render_mesh.has_morph_targets()
            || !samples.had_data
            || size.width != render_mesh.vertex_count
            || size.depth_or_array_layers != 1
            || samples.texture_descriptor.format != TextureFormat::Rgba32Uint
            || binding != samples.texture_view.id()
        {
            return None;
        }
        self.pipelines.get_render_pipeline(pipeline)?;
        let descriptor = self.pipelines.get_render_pipeline_descriptor(pipeline);
        let vertex = prepared.properties.get_shader(MaterialVertexShader)?;
        let fragment = prepared.properties.get_shader(MaterialFragmentShader)?;
        let has_def = |defs: &[bevy_shader::ShaderDefVal]| {
            defs.iter().any(|def| matches!(def, bevy_shader::ShaderDefVal::Bool(name, true) if name.as_ref() == source.shader_def))
        };
        let fragment_state = descriptor.fragment.as_ref()?;
        (descriptor.vertex.shader == vertex
            && has_def(&descriptor.vertex.shader_defs)
            && fragment_state.shader == fragment
            && has_def(&fragment_state.shader_defs))
        .then_some(source.bounds)
    }
}
