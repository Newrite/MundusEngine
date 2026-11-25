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
        textures.depth.is_some()
            && textures.deferred.is_some()
            && textures.deferred_lighting_pass_id.is_some()
            && (!motion || textures.motion_vectors.is_some())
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
        // Stock singletons and explicit placement batches can use different
        // queue types. Both must have the exact mesh/material bin in this view.
        let queued = match material.properties.render_phase_type {
            RenderPhaseType::Opaque => self
                .opaque
                .get(&view)
                .is_some_and(|phase| phase.has_queued_mesh(entity, &bin.0, &bin.1)),
            RenderPhaseType::AlphaMask => self
                .masked
                .get(&view)
                .is_some_and(|phase| phase.has_queued_mesh(entity, &bin.0, &bin.1)),
            _ => false,
        };
        Ok(queued && pipeline_ready(cache, pipeline)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::render::{
        batching::gpu_preprocessing::GpuPreprocessingMode,
        render_phase::{BinnedRenderPhaseType, DrawFunctionId, InputUniformIndex},
    };

    #[test]
    fn deferred_readiness_accepts_stock_mesh_bins() {
        let mut world = World::new();
        let camera = MainEntity::from(world.spawn_empty().id());
        let draw = world.spawn_empty().id();
        let entity = MainEntity::from(draw);
        let view = RetainedViewEntity::new(camera, None, 0);
        let mut phases = ViewBinnedRenderPhases::<AlphaMask3dDeferred>::default();
        phases.prepare_for_new_frame(view, GpuPreprocessingMode::Culling);
        let phase = phases.get_mut(&view).unwrap();
        let batch = OpaqueNoLightmap3dBatchSetKey {
            draw_function: DrawFunctionId(0),
            pipeline: CachedRenderPipelineId::INVALID,
            material_bind_group_index: Some(0),
            slabs: default(),
        };
        let mut other_batch = batch.clone();
        other_batch.material_bind_group_index = Some(1);
        let meshes = Assets::<Mesh>::default();
        let mesh = meshes.reserve_handle();
        let other_mesh = meshes.reserve_handle();
        let bin = OpaqueNoLightmap3dBinKey {
            asset_id: mesh.id().into(),
        };
        let other_bin = OpaqueNoLightmap3dBinKey {
            asset_id: other_mesh.id().into(),
        };

        for (phase_type, expected) in [
            (BinnedRenderPhaseType::BatchableMesh, true),
            (BinnedRenderPhaseType::MultidrawableMesh, true),
            (BinnedRenderPhaseType::UnbatchableMesh, true),
            (BinnedRenderPhaseType::NonMesh, false),
        ] {
            phase.add(
                batch.clone(),
                bin.clone(),
                (draw, entity),
                InputUniformIndex(0),
                phase_type,
            );
            assert_eq!(phase.has_queued_mesh(entity, &batch, &bin), expected);
            assert!(!phase.has_queued_mesh(entity, &other_batch, &bin));
            assert!(!phase.has_queued_mesh(entity, &batch, &other_bin));
            assert!(!phase.has_queued_mesh(camera, &batch, &bin));
            phase.remove(entity);
            assert!(!phase.has_queued_mesh(entity, &batch, &bin));
        }
    }
}
