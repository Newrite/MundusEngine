use super::*;
use bevy::{
    core_pipeline::{
        deferred::{
            AlphaMask3dDeferred, Opaque3dDeferred, copy_lighting_id::DeferredLightingIdDepthTexture,
        },
        prepass::{
            MotionVectorPrepass, OpaqueNoLightmap3dBatchSetKey, OpaqueNoLightmap3dBinKey,
            ViewPrepassTextures,
        },
    },
    material::{RenderPhaseType, descriptor::PipelineDescriptor},
    pbr::{SpecializedPrepassMaterialPipelineCache, deferred::DeferredLightingPipeline},
    render::mesh::allocator::MeshAllocator,
};

#[derive(SystemParam)]
pub struct DeferredReadiness<'w, 's> {
    views: Query<
        'w,
        's,
        (
            &'static MainEntity,
            Option<&'static DeferredLightingPipeline>,
            &'static ViewPrepassTextures,
            Has<MotionVectorPrepass>,
        ),
        With<DeferredLightingIdDepthTexture>,
    >,
    specialized: Res<'w, SpecializedPrepassMaterialPipelineCache>,
    opaque: Res<'w, ViewBinnedRenderPhases<Opaque3dDeferred>>,
    masked: Res<'w, ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    allocator: Res<'w, MeshAllocator>,
}

impl DeferredReadiness<'_, '_> {
    /// Bevy's fullscreen ID-copy pipeline handle is private. Match the pinned
    /// Core3d descriptor in the real pipeline cache while a room is warming.
    pub(super) fn copy_ready(&self, cache: &PipelineCache) -> Result<bool, String> {
        let pipeline = cache.pipelines().find(|p| {
            matches!(
                &p.descriptor, PipelineDescriptor::RenderPipelineDescriptor(d)
                    if d.label.as_deref() == Some("copy_deferred_lighting_id_pipeline")
            )
        });
        pipeline.map_or(Ok(false), |p| pipeline_state_ready(&p.state))
    }

    fn geometry_ready(textures: &ViewPrepassTextures, motion: bool) -> bool {
        textures.depth.is_some() && textures.deferred.is_some()
            && textures.deferred_lighting_pass_id.is_some() && (!motion || textures.motion_vectors.is_some())
    }

    pub(crate) fn geometry_view_ready(&self, eye: Entity, camera: Entity) -> bool {
        self.views.get(eye).is_ok_and(|(id, _, textures, motion)| {
            id.id() == camera && Self::geometry_ready(textures, motion)
        })
    }

    pub(crate) fn view_ready(&self, camera: Entity, cache: &PipelineCache) -> Result<bool, String> {
        let Some((_, Some(lighting), textures, motion)) =
            self.views.iter().find(|(id, ..)| id.id() == camera)
        else {
            return Ok(false);
        };
        Ok(Self::geometry_ready(textures, motion) && pipeline_ready(cache, lighting.pipeline_id)?)
    }

    pub(super) fn draw_ready(
        &self,
        camera: Entity,
        entity: Entity,
        mesh: AssetId<Mesh>,
        material: &PreparedMaterial,
        cache: &PipelineCache,
    ) -> Result<bool, String> {
        let entity = MainEntity::from(entity);
        let view = RetainedViewEntity::new(camera.into(), None, 0);
        let Some(&(_, pipeline, draw_function)) =
            self.specialized.get(&view).and_then(|v| v.get(&entity))
        else {
            return Ok(false);
        };
        let Some(slabs) = self.allocator.mesh_slabs(&mesh) else {
            return Ok(false);
        };
        let bin = (
            OpaqueNoLightmap3dBatchSetKey {
                draw_function,
                pipeline,
                material_bind_group_index: Some(material.binding.group.0),
                slabs,
            },
            OpaqueNoLightmap3dBinKey {
                asset_id: mesh.into(),
            },
        );
        // Every eligible placement batch has NoAutomaticBatching. Confirm the
        // entity in its current view's exact mesh/material bin after LOD swaps.
        let members = match material.properties.render_phase_type {
            RenderPhaseType::Opaque => self
                .opaque
                .get(&view)
                .and_then(|phase| phase.unbatchable_meshes.get(&bin)),
            RenderPhaseType::AlphaMask => self
                .masked
                .get(&view)
                .and_then(|phase| phase.unbatchable_meshes.get(&bin)),
            _ => None,
        };
        Ok(
            members.is_some_and(|members| members.entities.contains_key(&entity))
                && pipeline_ready(cache, pipeline)?,
        )
    }
}
