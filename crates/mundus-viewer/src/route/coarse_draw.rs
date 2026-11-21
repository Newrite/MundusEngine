//! Proof-route receipts for each coarse terrain entity through stock draw commands.
use super::{Route, Step};
use crate::{Pilot, render::Surface, stream::Stream, terrain::TerrainStream};
use bevy::{
    core_pipeline::{core_3d::Opaque3d, prepass::Opaque3dPrepass},
    ecs::{
        query::ROQueryItem,
        system::{ReadOnlySystemParam, SystemParamItem, lifetimeless::SRes},
    },
    pbr::{
        DrawDepthOnlyPrepass, DrawMaterial, DrawPrepass, PreprocessBindGroups, PreprocessPipelines,
        RenderMeshInstances, SpecializedMaterialPipelineCache,
        SpecializedPrepassMaterialPipelineCache,
    },
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, Render, RenderApp, RenderSystems,
        batching::gpu_preprocessing::GpuPreprocessingSupport,
        render_phase::{
            DrawFunctions, PhaseItem, RenderCommand, RenderCommandResult, RenderCommandState,
            TrackedRenderPass, ViewBinnedRenderPhases,
        },
        render_resource::PipelineCache,
        sync_world::MainEntity,
        view::{ExtractedView, RetainedViewEntity},
    },
};
use std::{collections::BTreeMap, marker::PhantomData, sync::Mutex};

#[derive(Resource, Default)]
struct Requested {
    camera: Option<Entity>,
    space: String,
    step: Option<Step>,
    frame: u32,
    ready: bool,
    terrain: BTreeMap<Entity, ([u32; 2], AssetId<Mesh>)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Outcome {
    main_pipeline: bool,
    depth_pipeline: bool,
    main_bin: bool,
    depth_bin: bool,
    main_draw: Option<&'static str>,
    depth_draw: Option<&'static str>,
}

#[derive(Resource, Default)]
struct Outcomes(Mutex<BTreeMap<Entity, Outcome>>);

pub(super) fn install(app: &mut App) {
    let render = app.sub_app_mut(RenderApp);
    let world = render.world_mut();
    world.init_resource::<Requested>();
    world.init_resource::<Outcomes>();
    install_draw::<Opaque3d, DrawMaterial, false>(world);
    install_draw::<Opaque3dPrepass, DrawPrepass, true>(world);
    install_draw::<Opaque3dPrepass, DrawDepthOnlyPrepass, true>(world);
    render
        .add_systems(ExtractSchedule, request)
        .add_systems(
            Render,
            bins.after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        )
        .add_systems(
            Render,
            report
                .after(RenderSystems::Render)
                .before(RenderSystems::Cleanup),
        );
}

// Preserve the registered stock tuple and its early-return order. Only the
// actual command which rejects a terrain item can report its skip.
trait ObservedTuple<P: PhaseItem, const DEPTH: bool>: RenderCommand<P> {
    type Commands: RenderCommand<P> + Send + Sync + 'static;
}

macro_rules! observe_tuple {
    ($($command:ident => $stage:literal),+) => {
        impl<P: PhaseItem,const DEPTH:bool,$($command:RenderCommand<P> + Send + Sync + 'static),+> ObservedTuple<P,DEPTH> for ($($command,)+) {
            type Commands = ($(Observed<$command,DEPTH,$stage>,)+);
        }
    }
}
observe_tuple!(Pipeline => 0, View => 1, ViewArray => 2, MeshGroup => 3, Material => 4, Mesh => 5);

fn install_draw<
    P: PhaseItem,
    C: ObservedTuple<P, DEPTH> + Send + Sync + 'static,
    const DEPTH: bool,
>(
    world: &mut World,
) where
    <C::Commands as RenderCommand<P>>::Param: ReadOnlySystemParam,
{
    let id = world.resource::<DrawFunctions<P>>().read().id::<C>();
    let observed = RenderCommandState::<P, C::Commands>::new(world);
    world.resource::<DrawFunctions<P>>().write().draw_functions[id.0 as usize] = Box::new(observed);
}

struct Observed<C, const DEPTH: bool, const STAGE: usize>(PhantomData<C>);
impl<P: PhaseItem, C: RenderCommand<P>, const DEPTH: bool, const STAGE: usize> RenderCommand<P>
    for Observed<C, DEPTH, STAGE>
{
    type Param = (
        C::Param,
        SRes<Requested>,
        SRes<Outcomes>,
        SRes<RenderMeshInstances>,
    );
    type ViewQuery = (C::ViewQuery, &'static ExtractedView);
    type ItemQuery = C::ItemQuery;
    fn render<'w>(
        item: &P,
        (view, owner): ROQueryItem<'w, '_, Self::ViewQuery>,
        entity: Option<ROQueryItem<'w, '_, Self::ItemQuery>>,
        (stock, request, outcomes, meshes): SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let result = C::render(item, view, entity, stock, pass);
        if STAGE != 5 && matches!(result, RenderCommandResult::Success) {
            return result;
        }
        let main = item.main_entity();
        if request.camera == Some(owner.retained_view_entity.main_entity.id())
            && request
                .terrain
                .get(&main.id())
                .is_some_and(|&(_, expected)| Some(expected) == meshes.mesh_asset_id(main))
        {
            let code = match result {
                RenderCommandResult::Success if !item.batch_range().is_empty() => "submitted",
                RenderCommandResult::Success => "empty_range",
                RenderCommandResult::Skip => [
                    "skip_pipeline",
                    "skip_view",
                    "skip_view_array",
                    "skip_mesh_group",
                    "skip_material",
                    "skip_draw_mesh",
                ][STAGE],
                RenderCommandResult::Failure(_) => "failed",
            };
            let mut outcomes = outcomes.0.lock().unwrap();
            let row = outcomes.entry(main.id()).or_default();
            if DEPTH {
                row.depth_draw = Some(code)
            } else {
                row.main_draw = Some(code)
            }
        }
        result
    }
}

fn request(main: Res<MainWorld>, mut request: ResMut<Requested>, mut out: ResMut<Outcomes>) {
    request.terrain.clear();
    request.camera = None;
    out.0.get_mut().unwrap().clear();
    let Some(route) = main.get_resource::<Route>() else {
        return;
    };
    if !matches!(route.step, Step::Spawn | Step::TerrainStartup) {
        return;
    }
    let (Some(surface), Some(pilot), Some(stream)) = (
        main.get_resource::<Surface>(),
        main.get_resource::<Pilot>(),
        main.get_resource::<Stream>(),
    ) else {
        return;
    };
    request.space.clone_from(&pilot.space);
    request.camera = Some(surface.main_camera);
    request.step = Some(route.step);
    request.frame = route.frames;
    request.ready = stream.ready(&pilot.space);
    let terrain = main.resource::<TerrainStream>();
    for coord in super::terrain::PAGES {
        if let Some((entity, _)) = terrain.binding(&pilot.space, coord)
            && let Some(mesh) = main.get::<Mesh3d>(entity)
        {
            request.terrain.insert(entity, (coord, mesh.id()));
        }
    }
}

fn bins(
    request: Res<Requested>,
    mut out: ResMut<Outcomes>,
    pipelines: Res<PipelineCache>,
    main: Res<ViewBinnedRenderPhases<Opaque3d>>,
    depth: Res<ViewBinnedRenderPhases<Opaque3dPrepass>>,
    specialized: Res<SpecializedMaterialPipelineCache>,
    prepass: Res<SpecializedPrepassMaterialPipelineCache>,
) {
    let Some(camera) = request.camera else { return };
    let view = RetainedViewEntity::new(camera.into(), None, 0);
    let rows = out.0.get_mut().unwrap();
    for (&entity, &(_, mesh)) in &request.terrain {
        let id = MainEntity::from(entity);
        let row = rows.entry(entity).or_default();
        row.main_pipeline = specialized
            .get(&view)
            .and_then(|v| v.get(&id))
            .is_some_and(|p| pipelines.get_render_pipeline(*p).is_some());
        row.depth_pipeline = prepass
            .get(&view)
            .and_then(|v| v.get(&id))
            .is_some_and(|(_, p, _)| pipelines.get_render_pipeline(*p).is_some());
        macro_rules! contains {
            ($phases:ident) => {
                $phases.get(&view).is_some_and(|phase| {
                    phase.batchable_meshes.iter().any(|((_, b), members)| {
                        b.asset_id == mesh.untyped() && members.entities().contains_key(&id)
                    }) || phase.unbatchable_meshes.iter().any(|((_, b), members)| {
                        b.asset_id == mesh.untyped() && members.entities.contains_key(&id)
                    })
                })
            };
        }
        row.main_bin = contains!(main);
        row.depth_bin = contains!(depth);
    }
}

#[derive(PartialEq)]
struct FrameState {
    step: Option<Step>,
    ready: bool,
    compute: bool,
    bindings: bool,
    outcome: Outcome,
}

fn report(
    request: Res<Requested>,
    out: Res<Outcomes>,
    mut previous: Local<BTreeMap<Entity, FrameState>>,
    views: Query<(&ExtractedView, Has<PreprocessBindGroups>)>,
    preprocess: Option<Res<PreprocessPipelines>>,
    pipelines: Res<PipelineCache>,
    support: Res<GpuPreprocessingSupport>,
) {
    let Some(camera) = request.camera else { return };
    let compute = preprocess
        .as_ref()
        .is_none_or(|p| p.pipelines_are_loaded(&pipelines, &support));
    let bindings = preprocess.is_none()
        || views.iter().any(|(v, b)| {
            v.retained_view_entity == RetainedViewEntity::new(camera.into(), None, 0) && b
        });
    for (&entity, &row) in out.0.lock().unwrap().iter() {
        let frame = FrameState {
            step: request.step,
            ready: request.ready,
            compute,
            bindings,
            outcome: row,
        };
        if previous.get(&entity) == Some(&frame) {
            continue;
        }
        previous.insert(entity, frame);
        let (coord, mesh) = request.terrain[&entity];
        info!(
            "coarse_draw_receipt space={} camera={camera:?} page={coord:?} entity={entity:?} mesh={mesh:?} step={:?} frame={} room_ready={} preprocess={compute} bindings={bindings} main_pipeline={} depth_pipeline={} main_bin={} depth_bin={} main={:?} depth={:?}",
            request.space,
            request.step,
            request.frame,
            request.ready,
            row.main_pipeline,
            row.depth_pipeline,
            row.main_bin,
            row.depth_bin,
            row.main_draw,
            row.depth_draw
        );
    }
}
