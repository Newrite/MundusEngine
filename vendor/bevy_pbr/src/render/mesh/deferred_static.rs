//! Record ordinary static G-buffer draws from the current prepared phase.
use super::*;
use crate::{
    PreparedMaterial, RenderMaterialInstances,
    prepass::{DrawPrepass, PrepassViewBindGroup},
};
use bevy_core_pipeline::{
    deferred::EarlyDeferredDraw,
    prepass::{OpaqueNoLightmap3dBatchSetKey, OpaqueNoLightmap3dBinKey, PreviousViewUniformOffset},
};
use bevy_render::{
    erased_render_asset::ErasedRenderAssets,
    material_bind_groups::MaterialBindGroupAllocators,
    render_phase::{
        BinnedPhaseItem, BinnedRenderPhase, CachedRenderPipelinePhaseItem, DrawError,
        DrawFunctions, PreparedBinnedItemKind,
    },
    view::ViewUniformOffset,
};
use core::ops::ControlFlow;

pub(crate) fn draw() -> EarlyDeferredDraw {
    EarlyDeferredDraw {
        opaque: render::<Opaque3dDeferred>,
        alpha_mask: render::<AlphaMask3dDeferred>,
    }
}

struct ViewBindings<'w> {
    group: &'w BindGroup,
    empty: &'w BindGroup,
    offsets: [u32; 2],
    count: usize,
}

fn render<'w, P>(
    world: &'w World,
    view: Entity,
    phase: &BinnedRenderPhase<P>,
    pass: &mut TrackedRenderPass<'w>,
) -> Option<Result<(), DrawError>>
where
    P: BinnedPhaseItem<
            BatchSetKey = OpaqueNoLightmap3dBatchSetKey,
            BinKey = OpaqueNoLightmap3dBinKey,
        > + CachedRenderPipelinePhaseItem,
{
    world.get::<NoIndirectDrawing>(view)?;
    world.get::<MainViewMeshLodCamera>(view)?;
    if phase.unbatchable_meshes.is_empty() || pass.phase_draws_complete() {
        return None;
    }
    let cache = world.get_resource::<PipelineCache>()?;
    if let Some(preprocess) = world.get_resource::<PreprocessPipelines>() {
        world.get::<PreprocessBindGroups>(view)?;
        if !preprocess.pipelines_are_loaded(cache, world.get_resource::<GpuPreprocessingSupport>()?)
        {
            return None;
        }
    }
    let prepass = world.get_resource::<PrepassViewBindGroup>()?;
    let current = world.get::<ViewUniformOffset>(view)?.offset;
    let previous = world
        .get::<MotionVectorPrepass>(view)
        .and_then(|_| world.get::<PreviousViewUniformOffset>(view));
    let bindings = if let Some(previous) = previous {
        ViewBindings {
            group: prepass.motion_vectors.as_ref()?,
            empty: &prepass.empty_bind_group,
            offsets: [current, previous.offset],
            count: 2,
        }
    } else {
        ViewBindings {
            group: prepass.no_motion_vectors.as_ref()?,
            empty: &prepass.empty_bind_group,
            offsets: [current, 0],
            count: 1,
        }
    };
    let known_draw = world
        .resource::<DrawFunctions<P>>()
        .read()
        .get_id::<DrawPrepass>()?;
    let models = world.get_resource::<StaticMeshInstanceBuffers>()?;
    let instances = world.get_resource::<RenderMeshInstances>()?;
    let material_instances = world.get_resource::<RenderMaterialInstances>()?;
    let materials = world.get_resource::<ErasedRenderAssets<PreparedMaterial>>()?;
    let allocators = world.get_resource::<MaterialBindGroupAllocators>()?;
    let meshes = world.get_resource::<RenderAssets<RenderMesh>>()?;
    let allocator = world.get_resource::<MeshAllocator>()?;
    let planar = world
        .get_resource::<StockPlanarLods>()
        .and_then(|stock| stock.phase::<P>(view));
    // The reflected LOD path has its own coverage and per-draw receipts.
    if planar.is_some() {
        return None;
    }

    let mut pipeline = None;
    let mut resolved = 0_u64;
    let result = phase.render_with_replacements(pass, world, view, |pass, item, kind| {
        let recorded = (|| {
            if kind != PreparedBinnedItemKind::Unbatchable
                || item.draw_function() != known_draw
                || !matches!(item.extra_index(), PhaseItemExtraIndex::None)
            {
                return None;
            }
            let entity = item.main_entity();
            if models.primary_blocks::<P>(Some(view), entity) {
                return None;
            }
            let source = instances.mesh_asset_id(entity)?;
            let (model, rows, authored_material, _) = models.stock_rigid_rows(entity, source)?;
            if material_instances.mesh_material(entity)? != authored_material.untyped() {
                return None;
            }
            let cached = item.cached_pipeline();
            if pipeline.is_none_or(|(id, _)| id != cached) {
                pipeline = Some((cached, cache.get_render_pipeline(cached)));
            }
            let pipeline = pipeline?.1?;
            let material = material_instances.bind_group(entity, materials, allocators)?;
            let main_lod = world
                .get::<MainViewMeshLod>(item.entity())
                .filter(|lod| lod.0.current(entity, lod.0.source, models));
            let geometry =
                DrawMesh::color_geometry_override(source, main_lod, None, meshes, allocator)
                    .or_else(|| ShadowDrawGeometry::get(source, meshes, allocator))?;
            let instances = rows.end - rows.start;
            let issued = geometry.draw_ready_indexed(pass, rows, |pass| {
                pass.set_item_pipeline(cached, pipeline);
                pass.set_bind_group(0, bindings.group, &bindings.offsets[..bindings.count]);
                pass.set_bind_group(1, bindings.empty, &[]);
                pass.set_bind_group(2, model, &[]);
                pass.set_bind_group(3, material, &[]);
            });
            if issued {
                let (_, count, _) = geometry
                    .indexed_submission()
                    .expect("issued indexed geometry");
                models.observe_primary::<P>(Some(view), entity, count, instances);
            }
            Some(issued)
        })()
        .unwrap_or(false);
        resolved += u64::from(recorded);
        ControlFlow::Continue(!recorded)
    });
    tracing::debug!(target: "bevy_core_pipeline::gbuffer_work", ?view,
        phase = core::any::type_name::<P>(), resolved, "static G-buffer commands");
    Some(result.map(|_| ()))
}
