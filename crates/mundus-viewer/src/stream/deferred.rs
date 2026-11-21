use super::*;
use bevy::{
    core_pipeline::{
        core_3d::{Opaque3d, Opaque3dBatchSetKey, Opaque3dBinKey},
        deferred::{
            AlphaMask3dDeferred, Opaque3dDeferred, copy_lighting_id::DeferredLightingIdDepthTexture,
        },
        prepass::{
            MotionVectorPrepass, Opaque3dPrepass, OpaqueNoLightmap3dBatchSetKey,
            OpaqueNoLightmap3dBinKey, ViewPrepassTextures,
        },
    },
    material::{RenderPhaseType, descriptor::PipelineDescriptor},
    pbr::{
        MainPassOpaqueDrawFunction, PrepassOpaqueDepthOnlyDrawFunction, PreprocessBindGroups,
        PreprocessPipelines, SpecializedPrepassMaterialPipelineCache,
        deferred::DeferredLightingPipeline,
    },
    render::{
        batching::gpu_preprocessing::GpuPreprocessingSupport, mesh::allocator::MeshAllocator,
    },
};

pub(super) fn report_ready(
    draws: &PlacementDraws,
    materials: &ErasedRenderAssets<PreparedMaterial>,
    space: &str,
    camera: Entity,
) {
    let mut opaque = 0u64;
    let mut masked = 0u64;
    for (i, &count) in draws.static_draws.counts.iter().enumerate() {
        let material = draws.assets[draws.static_draws.start + i].2;
        let Some(material) = materials.get(material.untyped()) else {
            continue;
        };
        if material.properties.render_method == OpaqueRendererMethod::Deferred {
            match material.properties.render_phase_type {
                RenderPhaseType::Opaque => opaque += u64::from(count),
                RenderPhaseType::AlphaMask => masked += u64::from(count),
                _ => {}
            }
        }
    }
    if opaque != 0 || masked != 0 {
        info!(
            "deferred_static_ready space={space} camera={camera:?} opaque_instances={opaque} masked_instances={masked}"
        );
    }
}

type DeferredView = (
    &'static MainEntity,
    &'static DeferredLightingPipeline,
    &'static ViewPrepassTextures,
    Has<MotionVectorPrepass>,
    Has<PreprocessBindGroups>,
);

#[derive(SystemParam)]
pub struct DeferredReadiness<'w, 's> {
    views: Query<'w, 's, DeferredView, With<DeferredLightingIdDepthTexture>>,
    specialized: Res<'w, SpecializedPrepassMaterialPipelineCache>,
    opaque: Res<'w, ViewBinnedRenderPhases<Opaque3dDeferred>>,
    masked: Res<'w, ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    allocator: Res<'w, MeshAllocator>,
    preprocessing: Option<Res<'w, PreprocessPipelines>>,
    support: Res<'w, GpuPreprocessingSupport>,
    forward: Res<'w, ViewBinnedRenderPhases<Opaque3d>>,
    depth: Res<'w, ViewBinnedRenderPhases<Opaque3dPrepass>>,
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

    pub(super) fn view_ready(&self, camera: Entity, cache: &PipelineCache) -> Result<bool, String> {
        let Some((_, lighting, textures, motion, has_bindings)) =
            self.views.iter().find(|(id, ..)| id.id() == camera)
        else {
            return Ok(false);
        };
        // DrawMesh skips all geometry, even on direct cameras, while the
        // device's preprocessing pipelines or this eye's bindings are absent.
        Ok(self
            .preprocessing
            .as_ref()
            .is_none_or(|p| has_bindings && p.pipelines_are_loaded(cache, &self.support))
            && textures.depth.is_some()
            && textures.deferred.is_some()
            && textures.deferred_lighting_pass_id.is_some()
            && (!motion || textures.motion_vectors.is_some())
            && pipeline_ready(cache, lighting.pipeline_id)?)
    }

    /// The streamed terrain producer emits forward opaque, unlightmapped
    /// meshes. Both phases must contain this owner's current mesh before the
    /// room can expose its coarse cover. Startup uses NoFrustumCulling.
    pub(super) fn terrain_ready(
        &self,
        camera: Entity,
        entity: Entity,
        mesh: AssetId<Mesh>,
        material: &PreparedMaterial,
        main_pipeline: CachedRenderPipelineId,
        cache: &PipelineCache,
    ) -> Result<bool, String> {
        let id = MainEntity::from(entity);
        let view = RetainedViewEntity::new(camera.into(), None, 0);
        let Some(slabs) = self.allocator.mesh_slabs(&mesh) else {
            return Ok(false);
        };
        let Some(main_function) = material
            .properties
            .get_draw_function(MainPassOpaqueDrawFunction)
        else {
            return Ok(false);
        };
        let Some(&(_, depth_pipeline, depth_function)) =
            self.specialized.get(&view).and_then(|draws| draws.get(&id))
        else {
            return Ok(false);
        };
        let Some(opaque) = self.forward.get(&view) else {
            return Ok(false);
        };
        let Some(depth) = self.depth.get(&view) else {
            return Ok(false);
        };
        let main_key = (
            Opaque3dBatchSetKey {
                pipeline: main_pipeline,
                draw_function: main_function,
                material_bind_group_index: Some(material.binding.group.0),
                slabs,
                lightmap_slab: None,
            },
            Opaque3dBinKey {
                asset_id: mesh.untyped(),
            },
        );
        let depth_only = material
            .properties
            .get_draw_function(PrepassOpaqueDepthOnlyDrawFunction)
            == Some(depth_function);
        let depth_key = (
            OpaqueNoLightmap3dBatchSetKey {
                pipeline: depth_pipeline,
                draw_function: depth_function,
                material_bind_group_index: (!depth_only).then_some(material.binding.group.0),
                slabs,
            },
            OpaqueNoLightmap3dBinKey {
                asset_id: mesh.untyped(),
            },
        );
        macro_rules! queued {
            ($phase:ident,$key:ident) => {
                $phase
                    .batchable_meshes
                    .get(&$key)
                    .is_some_and(|b| b.entities().contains_key(&id))
                    || $phase
                        .unbatchable_meshes
                        .get(&$key)
                        .is_some_and(|b| b.entities.contains_key(&id))
            };
        }
        Ok(queued!(opaque, main_key)
            && queued!(depth, depth_key)
            && pipeline_ready(cache, main_pipeline)?
            && pipeline_ready(cache, depth_pipeline)?)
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
