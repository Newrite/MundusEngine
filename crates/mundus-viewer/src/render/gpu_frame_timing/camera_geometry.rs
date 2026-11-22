//! Receipts from the stock direct DrawMesh command, after its actual readiness gates.
//! Only sampled render epochs exchange draw functions. IDs, queueing and geometry stay intact.
//! Phase rows count each successful rigid indexed triangle-list draw once, including
//! ordinary batched meshes and static groups. Mesh rows break down the same totals.
//! The two pending counts belong to the whole view's material queues; no phase is
//! assigned before specialization. Skips are attempts rejected by a stock command.
//! Observer CPU measures collection and registry exchange on the render thread(s).
//! It excludes stock commands, ECS argument fetching and asynchronous CSV formatting.
use super::{Timing, timeline::Frame};
use crate::{geometry::handle_text, render::Surface};
use bevy::{
    core_pipeline::{
        core_3d::{AlphaMask3d, Opaque3d},
        deferred::{AlphaMask3dDeferred, Opaque3dDeferred},
        prepass::{AlphaMask3dPrepass, Opaque3dPrepass},
    },
    ecs::{
        query::ROQueryItem,
        system::{ReadOnlySystemParam, SystemParamItem, lifetimeless::SRes},
    },
    pbr::{
        DrawDepthOnlyPrepass, DrawMaterial, DrawMaterialMesh, DrawPrepass,
        DrawStaticIndexedMaterial, PendingMeshMaterialQueues, PendingPrepassMeshMaterialQueues,
        RenderMeshInstances, StaticIndexedDraws, StaticMeshInstanceBuffers,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        mesh::{RenderMesh, RenderMeshBufferInfo},
        render_asset::RenderAssets,
        render_phase::{
            BinnedPhaseItem, Draw, DrawFunctionId, DrawFunctions, PhaseItemExtraIndex,
            RenderCommand, RenderCommandResult, RenderCommandState, TrackedRenderPass,
            ViewBinnedRenderPhases,
        },
        render_resource::PrimitiveTopology,
        view::{ExtractedView, NoIndirectDrawing, RetainedViewEntity},
    },
};
use std::{
    collections::BTreeMap,
    io::{self, Write},
    marker::PhantomData,
    sync::Mutex,
    time::{Duration, Instant},
};

pub(super) const HEADER: &str = "flight_row,phase,record,view_status,mesh_handle,queued_mesh_entities,unsupported_custom_mesh_entities,nonmesh_entities,multidraw_sets,ready_draws,ordinary_instances,static_instances,indexed_triangles,skipped_draws,failed_draws,unsupported_draws,observer_cpu_ns,pending_main_view_materials,pending_prepass_view_materials";
const NAMES: [&str; 6] = [
    "opaque",
    "alpha_mask",
    "early_prepass_opaque",
    "early_prepass_alpha_mask",
    "deferred_opaque",
    "deferred_alpha_mask",
];

trait CameraPhase: BinnedPhaseItem {
    const INDEX: usize;
    fn function(key: &Self::BatchSetKey) -> DrawFunctionId;
}
macro_rules! phase {
    ($phase:ty, $index:literal) => {
        impl CameraPhase for $phase {
            const INDEX: usize = $index;
            fn function(key: &Self::BatchSetKey) -> DrawFunctionId {
                key.draw_function
            }
        }
    };
}
phase!(Opaque3d, 0);
phase!(AlphaMask3d, 1);
phase!(Opaque3dPrepass, 2);
phase!(AlphaMask3dPrepass, 3);
phase!(Opaque3dDeferred, 4);
phase!(AlphaMask3dDeferred, 5);

#[derive(Default)]
struct Inputs {
    draws: u64,
    ordinary: u64,
    grouped: u64,
    triangles: u64,
}

impl Inputs {
    fn record(&mut self, index_count: u32, batch: u32, grouped: Option<u32>) {
        self.draws += 1;
        let instances = if let Some(instances) = grouped {
            self.grouped += u64::from(instances);
            instances
        } else {
            self.ordinary += u64::from(batch);
            batch
        };
        self.triangles += u64::from(index_count / 3) * u64::from(instances);
    }
}

#[derive(Default)]
struct Phase {
    present: bool,
    queued_mesh: usize,
    custom_mesh: usize,
    nonmesh: usize,
    multidraw_sets: usize,
    inputs: Inputs,
    meshes: BTreeMap<AssetId<Mesh>, Inputs>,
    skipped: u64,
    failed: u64,
    unsupported: u64,
    cpu: Duration,
}

struct DrawInput {
    mesh: AssetId<Mesh>,
    indices: u32,
    batch: u32,
    grouped: Option<u32>,
}

impl Phase {
    fn observe(&mut self, result: &RenderCommandResult, input: impl FnOnce() -> Option<DrawInput>) {
        match result {
            RenderCommandResult::Skip => self.skipped += 1,
            RenderCommandResult::Failure(_) => self.failed += 1,
            RenderCommandResult::Success => {
                if let Some(input) = input() {
                    self.inputs
                        .record(input.indices, input.batch, input.grouped);
                    self.meshes.entry(input.mesh).or_default().record(
                        input.indices,
                        input.batch,
                        input.grouped,
                    );
                } else {
                    self.unsupported += 1;
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Sample {
    status: &'static str,
    pending_main: Option<usize>,
    pending_prepass: Option<usize>,
    phases: [Phase; NAMES.len()],
    setup: Duration,
}

#[derive(Resource, Default)]
struct MainCamera(Option<RetainedViewEntity>);

#[derive(Resource, Default)]
struct Capture {
    sample: Option<Sample>,
    view: Option<(Entity, RetainedViewEntity)>,
    phases: [Mutex<Phase>; NAMES.len()],
}

type DrawInputs = (
    SRes<RenderMeshInstances>,
    SRes<RenderAssets<RenderMesh>>,
    SRes<StaticMeshInstanceBuffers>,
    Option<SRes<StaticIndexedDraws>>,
);

// The stock tuple returns Skip even when a preceding bind/pipeline command rejects the
// item. Call it exactly once and preserve that result, then account only successful draws.
struct Measured<C>(PhantomData<C>);
impl<P: CameraPhase, C: RenderCommand<P>> RenderCommand<P> for Measured<C> {
    type Param = (C::Param, SRes<Capture>, DrawInputs);
    type ViewQuery = (C::ViewQuery, Entity);
    type ItemQuery = C::ItemQuery;

    fn render<'w>(
        item: &P,
        (view, view_entity): ROQueryItem<'w, '_, Self::ViewQuery>,
        entity: Option<ROQueryItem<'w, '_, Self::ItemQuery>>,
        (params, capture, (entities, meshes, buffers, indirect)): SystemParamItem<
            'w,
            '_,
            Self::Param,
        >,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let before = indirect.as_ref().map(|draws| draws.issued());
        let result = C::render(item, view, entity, params, pass);
        if capture.view.map(|v| v.0) != Some(view_entity) {
            return result;
        }
        let start = Instant::now();
        let mut phase = capture.phases[P::INDEX].lock().unwrap();
        phase.observe(&result, || {
            // The existing direct receipt cannot infer an indirect count from the
            // original model range. GPU readback owns these per-frame arguments.
            if before != indirect.as_ref().map(|draws| draws.issued()) {
                return None;
            }
            let id = entities.mesh_asset_id(item.main_entity())?;
            let mesh = meshes.get(id)?;
            let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
                return None;
            };
            let skinned = mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
                && mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT);
            if mesh.primitive_topology() != PrimitiveTopology::TriangleList
                || skinned
                || mesh.has_morph_targets()
                || matches!(
                    item.extra_index(),
                    PhaseItemExtraIndex::IndirectParametersIndex { .. }
                )
            {
                return None;
            }
            let batch = item.batch_range();
            Some(DrawInput {
                mesh: id,
                indices: count,
                batch: batch.end - batch.start,
                grouped: buffers.instance_count(item.main_entity(), id),
            })
        });
        phase.cpu += start.elapsed();
        result
    }
}

#[derive(Resource)]
struct Commands<P: CameraPhase> {
    alternate: Vec<(DrawFunctionId, Box<dyn Draw<P>>)>,
}

impl<P: CameraPhase> Commands<P> {
    fn exchange(&mut self, registry: &DrawFunctions<P>) {
        let mut registry = registry.write();
        for (id, function) in &mut self.alternate {
            std::mem::swap(&mut registry.draw_functions[id.0 as usize], function);
        }
    }
}

fn register<P, C, Registered: 'static>(world: &mut World)
where
    P: CameraPhase,
    C: RenderCommand<P> + Send + Sync + 'static,
    C::Param: ReadOnlySystemParam,
{
    let id = world
        .resource::<DrawFunctions<P>>()
        .read()
        .id::<Registered>();
    let measured = RenderCommandState::<P, Measured<C>>::new(world);
    let mut commands = world.get_resource_or_insert_with(|| Commands::<P> {
        alternate: Vec::new(),
    });
    commands.alternate.push((id, Box::new(measured)));
}

pub(super) fn install(app: &mut App) {
    let render = app.sub_app_mut(RenderApp);
    let world = render.world_mut();
    if world.contains_resource::<StaticIndexedDraws>() {
        register::<Opaque3d, DrawStaticIndexedMaterial, DrawMaterial>(world);
        register::<AlphaMask3d, DrawStaticIndexedMaterial, DrawMaterial>(world);
    } else {
        register::<Opaque3d, DrawMaterial, DrawMaterial>(world);
        register::<AlphaMask3d, DrawMaterial, DrawMaterial>(world);
    }
    let mixed = world
        .get_resource::<crate::render::static_group_hiz::Settings>()
        .is_some_and(|s| s.mixed_deferred);
    if world.contains_resource::<crate::render::static_group_hiz::seed::Seed>() {
        if mixed {
            register::<
                Opaque3dPrepass,
                DrawPrepass<crate::render::static_group_hiz::seed::ConfirmMesh>,
                DrawPrepass,
            >(world);
        } else {
            register::<Opaque3dPrepass, DrawPrepass<DrawMaterialMesh>, DrawPrepass>(world);
        }
        register::<Opaque3dPrepass, DrawDepthOnlyPrepass<DrawMaterialMesh>, DrawDepthOnlyPrepass>(
            world,
        );
        register::<AlphaMask3dPrepass, DrawPrepass<DrawMaterialMesh>, DrawPrepass>(world);
    } else {
        register::<Opaque3dPrepass, DrawPrepass, DrawPrepass>(world);
        register::<Opaque3dPrepass, DrawDepthOnlyPrepass, DrawDepthOnlyPrepass>(world);
        register::<AlphaMask3dPrepass, DrawPrepass, DrawPrepass>(world);
    }
    if mixed {
        register::<Opaque3dDeferred, DrawPrepass<DrawMaterialMesh>, DrawPrepass>(world);
        register::<AlphaMask3dDeferred, DrawPrepass<DrawMaterialMesh>, DrawPrepass>(world);
    } else {
        register::<Opaque3dDeferred, DrawPrepass, DrawPrepass>(world);
        register::<AlphaMask3dDeferred, DrawPrepass, DrawPrepass>(world);
    }
    render
        .init_resource::<MainCamera>()
        .init_resource::<Capture>()
        .add_systems(
            ExtractSchedule,
            |surface: Extract<Option<Res<Surface>>>, mut camera: ResMut<MainCamera>| {
                camera.0 = surface
                    .as_ref()
                    .map(|s| RetainedViewEntity::new(s.main_camera.into(), None, 0));
            },
        )
        .add_systems(
            Render,
            (
                begin,
                (
                    arm::<Opaque3d>,
                    arm::<AlphaMask3d>,
                    arm::<Opaque3dPrepass>,
                    arm::<AlphaMask3dPrepass>,
                    arm::<Opaque3dDeferred>,
                    arm::<AlphaMask3dDeferred>,
                ),
            )
                .chain()
                .run_if(|timing: Res<Timing>| timing.timeline.frame.as_ref().is_some_and(due))
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        )
        .add_systems(
            Render,
            (
                (
                    disarm::<Opaque3d>,
                    disarm::<AlphaMask3d>,
                    disarm::<Opaque3dPrepass>,
                    disarm::<AlphaMask3dPrepass>,
                    disarm::<Opaque3dDeferred>,
                    disarm::<AlphaMask3dDeferred>,
                ),
                finish,
            )
                .chain()
                .run_if(|capture: Res<Capture>| capture.sample.is_some())
                .after(RenderSystems::Render)
                .before(RenderSystems::Cleanup),
        );
}

fn due(frame: &Frame) -> bool {
    frame.first_return || frame.row().is_multiple_of(super::shadows::CADENCE)
}

fn begin(
    camera: Res<MainCamera>,
    views: Query<(Entity, &ExtractedView, Has<NoIndirectDrawing>)>,
    pending_main: Res<PendingMeshMaterialQueues>,
    pending_prepass: Res<PendingPrepassMeshMaterialQueues>,
    mut capture: ResMut<Capture>,
) {
    let start = Instant::now();
    let view = views
        .iter()
        .find(|(_, view, _)| Some(view.retained_view_entity) == camera.0);
    let status = match view {
        Some((entity, view, true)) => {
            capture.view = Some((entity, view.retained_view_entity));
            "direct"
        }
        Some(_) => "unsupported_indirect_view",
        None => "missing_main_view",
    };
    capture.sample = Some(Sample {
        status,
        pending_main: camera
            .0
            .and_then(|id| pending_main.get(&id).map(|q| q.current_frame.len())),
        pending_prepass: camera
            .0
            .and_then(|id| pending_prepass.get(&id).map(|q| q.current_frame.len())),
        setup: start.elapsed(),
        ..default()
    });
}

fn arm<P: CameraPhase>(
    capture: Res<Capture>,
    mut commands: ResMut<Commands<P>>,
    registry: Res<DrawFunctions<P>>,
    phases: Res<ViewBinnedRenderPhases<P>>,
) {
    let Some((_, view)) = capture.view else {
        return;
    };
    let start = Instant::now();
    commands.exchange(&registry);
    let mut row = capture.phases[P::INDEX].lock().unwrap();
    if let Some(phase) = phases.get(&view) {
        row.present = true;
        row.multidraw_sets = phase.multidrawable_meshes.len();
        row.nonmesh = phase
            .non_mesh_items
            .values()
            .map(|bin| bin.entities.len())
            .sum();
        for (key, members) in phase
            .batchable_meshes
            .iter()
            .map(|((key, _), bin)| (key, bin.entities().len()))
            .chain(
                phase
                    .unbatchable_meshes
                    .iter()
                    .map(|((key, _), bin)| (key, bin.entities.len())),
            )
        {
            if commands
                .alternate
                .iter()
                .any(|(id, _)| *id == P::function(key))
            {
                row.queued_mesh += members;
            } else {
                row.custom_mesh += members;
            }
        }
    }
    row.cpu += start.elapsed();
}

fn disarm<P: CameraPhase>(
    capture: Res<Capture>,
    mut commands: ResMut<Commands<P>>,
    registry: Res<DrawFunctions<P>>,
) {
    if capture.view.is_some() {
        let start = Instant::now();
        commands.exchange(&registry);
        capture.phases[P::INDEX].lock().unwrap().cpu += start.elapsed();
    }
}

fn finish(mut capture: ResMut<Capture>, mut timing: ResMut<Timing>) {
    let Some(mut sample) = capture.sample.take() else {
        return;
    };
    let start = Instant::now();
    capture.view = None;
    for (dst, src) in sample.phases.iter_mut().zip(&mut capture.phases) {
        *dst = std::mem::take(src.get_mut().unwrap());
    }
    sample.setup += start.elapsed();
    if let Some(frame) = timing.timeline.frame.as_mut() {
        frame.camera_geometry = Some(Box::new(sample));
    }
}

pub(super) fn write(frame: &Frame, out: &mut impl Write) -> io::Result<()> {
    if !frame.extracted() || !due(frame) {
        return Ok(());
    }
    let row = frame.row();
    let Some(sample) = &frame.camera_geometry else {
        return writeln!(out, "{row},,sample,unobserved,,,,,,,,,,,,,,,");
    };
    writeln!(
        out,
        "{row},,sample,{},,,,,,,,,,,,,{},{},{}",
        sample.status,
        sample.setup.as_nanos(),
        sample
            .pending_main
            .map(|n| n.to_string())
            .unwrap_or_default(),
        sample
            .pending_prepass
            .map(|n| n.to_string())
            .unwrap_or_default()
    )?;
    for (name, phase) in NAMES.into_iter().zip(&sample.phases) {
        let status = if sample.status != "direct" {
            sample.status
        } else if phase.present {
            "present"
        } else {
            "absent"
        };
        let n = &phase.inputs;
        writeln!(
            out,
            "{row},{name},phase,{status},,{},{},{},{},{},{},{},{},{},{},{},{},,",
            phase.queued_mesh,
            phase.custom_mesh,
            phase.nonmesh,
            phase.multidraw_sets,
            n.draws,
            n.ordinary,
            n.grouped,
            n.triangles,
            phase.skipped,
            phase.failed,
            phase.unsupported,
            phase.cpu.as_nanos()
        )?;
        for (&mesh, n) in &phase.meshes {
            writeln!(
                out,
                "{row},{name},mesh,{status},{},,,,,{},{},{},{},,,,,,",
                handle_text(mesh),
                n.draws,
                n.ordinary,
                n.grouped,
                n.triangles
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::timeline::{Clock, RenderTimeline, Snapshot};
    use super::*;
    use std::sync::{Arc, atomic::AtomicU64};

    #[test]
    fn camera_geometry_exchanges_only_the_stock_command_and_restores_its_id() {
        let mut world = World::new();
        let functions = DrawFunctions::<Opaque3d>::default();
        let stock = RenderCommandState::<Opaque3d, DrawMaterial>::new(&mut world);
        let other = RenderCommandState::<Opaque3d, ()>::new(&mut world);
        let stock_id = functions.write().add_with::<DrawMaterial, _>(stock);
        let other_id = functions.write().add_with::<(), _>(other);
        world.insert_resource(functions);
        register::<Opaque3d, DrawMaterial, DrawMaterial>(&mut world);
        world.resource_scope(|world, mut commands: Mut<Commands<Opaque3d>>| {
            let functions = world.resource::<DrawFunctions<Opaque3d>>();
            let address = |id: DrawFunctionId| {
                std::ptr::from_ref(functions.read().draw_functions[id.0 as usize].as_ref())
                    .cast::<()>()
            };
            let (stock, other) = (address(stock_id), address(other_id));
            commands.exchange(functions);
            assert_ne!(address(stock_id), stock);
            assert_eq!(address(other_id), other);
            assert_eq!(functions.read().id::<DrawMaterial>(), stock_id);
            commands.exchange(functions);
            assert_eq!(address(stock_id), stock);
            assert_eq!(address(other_id), other);
        });
    }

    #[test]
    fn camera_geometry_weights_each_successful_draw_by_its_actual_instance_range() {
        let mut phase = Phase::default();
        phase.observe(&RenderCommandResult::Skip, || panic!("skipped draw"));
        phase.observe(&RenderCommandResult::Failure("test"), || {
            panic!("failed draw")
        });
        phase.observe(&RenderCommandResult::Success, || None);
        phase.observe(&RenderCommandResult::Success, || {
            Some(DrawInput {
                mesh: AssetId::default(),
                indices: 300,
                batch: 1,
                grouped: Some(20),
            })
        });
        assert_eq!((phase.skipped, phase.failed, phase.unsupported), (1, 1, 1));
        assert_eq!((phase.inputs.draws, phase.inputs.triangles), (1, 2000));
        assert_eq!(
            phase.meshes[&AssetId::default()].triangles,
            phase.inputs.triangles
        );
        let mut n = Inputs::default();
        n.record(300, 7, None);
        n.record(18, 1, Some(20));
        n.record(30, 0, None);
        assert_eq!(
            (n.draws, n.ordinary, n.grouped, n.triangles),
            (3, 7, 20, 820)
        );
        let mut high = Inputs::default();
        high.record(300_000, 1, Some(100_000));
        assert_eq!(high.triangles, 10_000_000_000);
    }

    #[test]
    fn camera_geometry_receipts_separate_phases_partial_frames_and_first_turn() {
        let mut timeline = RenderTimeline::new(Clock::new(), Arc::new(AtomicU64::new(0)));
        let mut csv = Vec::new();
        for row in [7, 8, 9] {
            assert!(timeline.extract(row, Snapshot::test(row), 40));
            let mut frame = timeline.frame.take().unwrap();
            if row == 9 {
                frame.first_return = true;
                let mut sample = Sample {
                    status: "direct",
                    ..default()
                };
                let phase = &mut sample.phases[1];
                phase.present = true;
                phase.inputs.record(6, 1, Some(12));
                phase
                    .meshes
                    .entry(AssetId::default())
                    .or_default()
                    .record(6, 1, Some(12));
                phase.skipped = 2;
                phase.unsupported = 1;
                let masked = &mut sample.phases[AlphaMask3dDeferred::INDEX];
                masked.present = true;
                masked.inputs.record(9, 1, Some(4));
                frame.camera_geometry = Some(Box::new(sample));
            }
            write(&frame, &mut csv).unwrap();
        }
        let data = String::from_utf8(csv).unwrap();
        let rows: Vec<_> = data
            .lines()
            .map(|r| r.split(',').collect::<Vec<_>>())
            .collect();
        assert_eq!(rows.len(), 9);
        assert!(
            rows.iter().all(|r| r.len() == HEADER.split(',').count()),
            "{rows:?}"
        );
        assert_eq!(&rows[0][..4], ["8", "", "sample", "unobserved"]);
        assert_eq!(&rows[2][..4], ["9", "opaque", "phase", "absent"]);
        assert_eq!(&rows[3][..4], ["9", "alpha_mask", "phase", "present"]);
        assert_eq!(&rows[3][9..16], ["1", "0", "12", "24", "2", "0", "1"]);
        assert_eq!(&rows[4][9..13], &rows[3][9..13]);
        assert_eq!(
            &rows[5][..4],
            ["9", "early_prepass_opaque", "phase", "absent"]
        );
        assert_eq!(
            &rows[6][..4],
            ["9", "early_prepass_alpha_mask", "phase", "absent"]
        );
        assert_eq!(&rows[7][..4], ["9", "deferred_opaque", "phase", "absent"]);
        assert_eq!(
            &rows[8][..4],
            ["9", "deferred_alpha_mask", "phase", "present"]
        );
        assert_eq!(&rows[8][9..13], ["1", "0", "4", "12"]);
    }
}
