//! Record ordinary static G-buffer draws from the current prepared phase.
pub(crate) mod gpu_scene;
mod color_lods;

pub use color_lods::{StaticColorLod, StaticColorLods};
pub use gpu_scene::{
    PrepareStaticColorGpuScene, StaticColorCoverage, StaticColorRequirement, StaticGpuSceneBudget,
    resident_static_culling_supported, static_color_lods_confirmed,
};
pub(crate) use gpu_scene::{StaticColorSceneEnabled, StaticGpuSceneEnabled};

pub(crate) fn install(app: &mut bevy_app::App) {
    color_lods::install(app);
    gpu_scene::install(app);
}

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
        prepare: gpu_scene::encode,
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

trait StaticDeferredPhase:
    BinnedPhaseItem<BatchSetKey = OpaqueNoLightmap3dBatchSetKey, BinKey = OpaqueNoLightmap3dBinKey>
    + CachedRenderPipelinePhaseItem
{
    const INDEX: usize;
    fn queued_mesh(&self) -> &OpaqueNoLightmap3dBinKey;
}

impl StaticDeferredPhase for Opaque3dDeferred {
    const INDEX: usize = 0;

    fn queued_mesh(&self) -> &OpaqueNoLightmap3dBinKey {
        &self.bin_key
    }
}

impl StaticDeferredPhase for AlphaMask3dDeferred {
    const INDEX: usize = 1;

    fn queued_mesh(&self) -> &OpaqueNoLightmap3dBinKey {
        &self.bin_key
    }
}

fn view_bindings(world: &World, view: Entity) -> Option<ViewBindings<'_>> {
    world.get::<NoIndirectDrawing>(view)?;
    world.get::<MainViewMeshLodCamera>(view)?;
    let prepass = world.get_resource::<PrepassViewBindGroup>()?;
    let current = world.get::<ViewUniformOffset>(view)?.offset;
    let previous = world
        .get::<MotionVectorPrepass>(view)
        .and_then(|_| world.get::<PreviousViewUniformOffset>(view));
    Some(if let Some(previous) = previous {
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
    })
}

struct DrawSources<'w> {
    models: &'w StaticMeshInstanceBuffers,
    instances: &'w RenderMeshInstances,
    material_instances: &'w RenderMaterialInstances,
    materials: &'w ErasedRenderAssets<PreparedMaterial>,
    allocators: &'w MaterialBindGroupAllocators,
    meshes: &'w RenderAssets<RenderMesh>,
    allocator: &'w MeshAllocator,
}

impl<'w> DrawSources<'w> {
    fn new(world: &'w World) -> Option<Self> {
        Some(Self {
            models: world.get_resource()?,
            instances: world.get_resource()?,
            material_instances: world.get_resource()?,
            materials: world.get_resource()?,
            allocators: world.get_resource()?,
            meshes: world.get_resource()?,
            allocator: world.get_resource()?,
        })
    }

    fn resolve<P: StaticDeferredPhase>(
        &self,
        world: &'w World,
        item: &P,
        kind: PreparedBinnedItemKind,
        known_draw: bevy_render::render_phase::DrawFunctionId,
    ) -> Option<StaticDraw<'w>> {
        if kind != PreparedBinnedItemKind::Unbatchable
            || item.draw_function() != known_draw
            || !matches!(item.extra_index(), PhaseItemExtraIndex::None)
        {
            return None;
        }
        let entity = item.main_entity();
        let source = self.instances.mesh_asset_id(entity)?;
        let model = self.models.stock_rigid_model(entity, source)?;
        if self.material_instances.mesh_material(entity)? != model.material.untyped() {
            return None;
        }
        let main_lod = world
            .get::<MainViewMeshLod>(item.entity())
            .filter(|lod| lod.0.current(entity, lod.0.source, self.models));
        Some(StaticDraw {
            source,
            main_lod,
            model,
        })
    }

    fn geometry(
        &self,
        source: AssetId<Mesh>,
        main_lod: Option<&MainViewMeshLod>,
    ) -> Option<ShadowDrawGeometry<'w>> {
        DrawMesh::color_geometry_override(source, main_lod, None, self.meshes, self.allocator)
            .or_else(|| ShadowDrawGeometry::get(source, self.meshes, self.allocator))
    }

    fn material(&self, id: AssetId<StandardMaterial>) -> Option<&'w BindGroup> {
        RenderMaterialInstances::bind_group_for_asset(id.untyped(), self.materials, self.allocators)
    }
}

struct StaticDraw<'w> {
    source: AssetId<Mesh>,
    main_lod: Option<&'w MainViewMeshLod>,
    model: static_instances::StockModelRows<'w>,
}

fn render<'w, P: StaticDeferredPhase>(
    world: &'w World,
    view: Entity,
    phase: &BinnedRenderPhase<P>,
    pass: &mut TrackedRenderPass<'w>,
) -> Option<Result<(), DrawError>> {
    if pass.phase_draws_complete() {
        return None;
    }
    let bindings = view_bindings(world, view)?;
    // The reflected LOD path has its own coverage and per-draw receipts.
    if world
        .get_resource::<StockPlanarLods>()
        .and_then(|stock| stock.phase::<P>(view))
        .is_some()
    {
        return None;
    }
    let cache = world.get_resource::<PipelineCache>()?;
    let known_draw = world
        .resource::<DrawFunctions<P>>()
        .read()
        .get_id::<DrawPrepass>()?;
    let sources = DrawSources::new(world)?;
    if let Err(error) = gpu_scene::draw::<P>(world, view, phase, pass, &bindings) {
        return Some(Err(error));
    }

    #[cfg(feature = "render-debug")]
    let diagnostic_replay = pass.is_diagnostic_replay();
    #[cfg(feature = "render-debug")]
    let replay_lease_draw = diagnostic_replay
        .then(|| static_instances::deferred_lease_draw_function::<P>(world))
        .flatten();
    let mut pipeline = None;
    let mut resolved = 0_u64;
    let result = phase.render_stock_with_replacements(pass, world, view, |pass, item, kind| {
        #[cfg(feature = "render-debug")]
        if diagnostic_replay
            && item.draw_function() != known_draw
            && Some(item.draw_function()) != replay_lease_draw
        {
            return ControlFlow::Continue(geometry_diagnostics::replay_grass_item(world, item, kind));
        }
        let recorded = (|| {
            let entity = item.main_entity();
            if sources.models.primary_blocks::<P>(Some(view), entity) {
                return None;
            }
            let StaticDraw {
                source,
                main_lod,
                model,
            } = sources.resolve(world, item, kind, known_draw)?;
            let material = sources.material(model.material)?;
            let geometry = sources.geometry(source, main_lod)?;
            let cached = item.cached_pipeline();
            if pipeline.is_none_or(|(id, _)| id != cached) {
                pipeline = Some((cached, cache.get_render_pipeline(cached)));
            }
            let pipeline = pipeline?.1?;
            let instances = model.range.end - model.range.start;
            #[cfg(feature = "render-debug")]
            let observed_range = pass.submitted_geometry().map(|_| model.range.clone());
            let issued = geometry.draw_ready_indexed(pass, model.range, |pass| {
                pass.set_item_pipeline(cached, pipeline);
                pass.set_bind_group(0, bindings.group, &bindings.offsets[..bindings.count]);
                pass.set_bind_group(1, bindings.empty, &[]);
                pass.set_bind_group(2, model.binding, &[]);
                pass.set_bind_group(3, material, &[]);
            });
            if issued && !pass.is_diagnostic_replay() {
                let (submitted_mesh, count, _) = geometry
                    .indexed_submission()
                    .expect("issued indexed geometry");
                #[cfg(feature = "render-debug")]
                if let Some(rows) = observed_range {
                    DrawMesh::record_geometry(pass, entity, source, submitted_mesh,
                        "deferred_direct", bevy_render::render_phase::GeometryOwnership::StaticModel,
                        rows, count, 0, None, None);
                }
                #[cfg(not(feature = "render-debug"))]
                let _ = submitted_mesh;
                sources
                    .models
                    .observe_primary::<P>(Some(view), entity, count, instances);
            }
            Some(issued)
        })()
        .unwrap_or(false);
        resolved += u64::from(recorded);
        ControlFlow::Continue(!recorded)
    });
    if !pass.is_diagnostic_replay() {
        tracing::debug!(target: "bevy_core_pipeline::gbuffer_work", ?view,
            phase = core::any::type_name::<P>(), resolved, "static G-buffer commands");
    }
    Some(result.map(|_| ()))
}

#[cfg(feature = "render-debug")]
pub(super) fn replay_primary<'w>(
    world: &'w World,
    eye: Entity,
    view: &ExtractedView,
    pass: &mut TrackedRenderPass<'w>,
) -> Result<(), DrawError> {
    fn record<'w, P: StaticDeferredPhase>(
        world: &'w World,
        eye: Entity,
        view: &ExtractedView,
        pass: &mut TrackedRenderPass<'w>,
    ) -> Result<(), DrawError> {
        if let Some(phase) = world.resource::<bevy_render::render_phase::ViewBinnedRenderPhases<P>>().get(&view.retained_view_entity) {
            if let Some(result) = render(world, eye, phase, pass) {
                result?;
            } else {
                let draw = world.resource::<DrawFunctions<P>>().read().id::<DrawPrepass>();
                let lease = static_instances::deferred_lease_draw_function::<P>(world);
                phase.render_filtered(pass, world, eye, |item, kind| {
                    ControlFlow::Continue(
                        item.draw_function() == draw
                            || Some(item.draw_function()) == lease
                            || geometry_diagnostics::replay_grass_item(world, item, kind),
                    )
                })?;
            }
        }
        Ok(())
    }

    record::<Opaque3dDeferred>(world, eye, view, pass)?;
    record::<AlphaMask3dDeferred>(world, eye, view, pass)
}
