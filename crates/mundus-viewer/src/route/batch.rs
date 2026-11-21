use std::sync::{Arc, Mutex};

use bevy::{
    core_pipeline::{core_3d::Opaque3d, deferred::Opaque3dDeferred},
    pbr::StaticMeshInstanceBuffers,
    prelude::*,
    render::{
        Render, RenderApp, RenderSystems, render_phase::ViewBinnedRenderPhases,
        render_resource::PipelineCache, sync_world::MainEntity, view::RetainedViewEntity,
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Draw {
    Automatic([Entity; 2]),
    Static { entity: Entity, visible: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Batch {
    camera: Entity,
    mesh: AssetId<Mesh>,
    draw: Draw,
    deferred: bool,
}

#[derive(Default)]
struct Observation {
    requested: Option<Batch>,
    observed_instances: Option<usize>,
}

#[derive(Resource, Clone, Default)]
pub(super) struct BatchProbe(Arc<Mutex<Observation>>);

impl BatchProbe {
    pub(super) fn instances(
        &self,
        camera: Entity,
        mesh: AssetId<Mesh>,
        draw: Draw,
        deferred: bool,
    ) -> Option<usize> {
        let mut state = self.0.lock().ok()?;
        let requested = Batch {
            camera,
            mesh,
            draw,
            deferred,
        };
        if state.requested != Some(requested) {
            *state = Observation {
                requested: Some(requested),
                observed_instances: None,
            };
        }
        state.observed_instances
    }
}

pub(crate) fn install_render_proof(app: &mut App) {
    super::coarse_draw::install(app);
    super::depth_motion::install(app);
    let probe = BatchProbe::default();
    app.insert_resource(probe.clone());
    app.sub_app_mut(RenderApp)
        .insert_resource(probe)
        .add_systems(
            Render,
            observe_opaque_batch
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        );
}

fn observe_opaque_batch(
    probe: Res<BatchProbe>,
    phases: Res<ViewBinnedRenderPhases<Opaque3d>>,
    deferred_phases: Res<ViewBinnedRenderPhases<Opaque3dDeferred>>,
    pipelines: Res<PipelineCache>,
    buffers: Res<StaticMeshInstanceBuffers>,
) {
    let Ok(mut state) = probe.0.lock() else {
        return;
    };
    let Some(request) = state.requested else {
        return;
    };
    if matches!(request.draw, Draw::Automatic(_)) && state.observed_instances.is_some() {
        return;
    }
    let view = RetainedViewEntity::new(request.camera.into(), None, 0);
    state.observed_instances = phases.get(&view).and_then(|phase| {
        let placements = match request.draw {
            Draw::Automatic(placements) => placements,
            Draw::Static { entity, visible } => {
                let entity = MainEntity::from(entity);
                let count = buffers.instance_count(entity, request.mesh)?;
                let forward = phase
                    .unbatchable_meshes
                    .iter()
                    .find_map(|((batch, bin), items)| {
                        (bin.asset_id == request.mesh.untyped()
                            && items.entities.contains_key(&entity))
                        .then_some(batch.pipeline)
                    });
                let deferred_phase = deferred_phases.get(&view);
                if request.deferred && deferred_phase.is_none() {
                    return None;
                }
                let deferred = deferred_phase.and_then(|phase| {
                    phase
                        .unbatchable_meshes
                        .iter()
                        .find_map(|((batch, bin), items)| {
                            (bin.asset_id == request.mesh.untyped()
                                && items.entities.contains_key(&entity))
                            .then_some(batch.pipeline)
                        })
                });
                return exact_phase(
                    visible,
                    request.deferred,
                    forward.map(|p| pipelines.get_render_pipeline(p).is_some()),
                    deferred.map(|p| pipelines.get_render_pipeline(p).is_some()),
                )
                .then_some(count as usize);
            }
        };
        phase
            .batchable_meshes
            .iter()
            .find_map(|((batch, bin), items)| {
                (bin.asset_id == request.mesh.untyped()
                    && pipelines.get_render_pipeline(batch.pipeline).is_some()
                    && placements
                        .iter()
                        .all(|entity| items.entities().contains_key(&MainEntity::from(*entity))))
                .then_some(items.entities().len())
            })
    });
}

fn exact_phase(
    visible: bool,
    expect_deferred: bool,
    forward: Option<bool>,
    deferred: Option<bool>,
) -> bool {
    match (visible, expect_deferred) {
        (false, _) => forward.is_none() && deferred.is_none(),
        (true, false) => forward == Some(true) && deferred.is_none(),
        (true, true) => deferred == Some(true) && forward.is_none(),
    }
}

#[test]
fn static_representative_requires_exclusive_ready_expected_phase() {
    assert!(exact_phase(true, true, None, Some(true)));
    assert!(exact_phase(true, false, Some(true), None));
    assert!(!exact_phase(true, true, Some(true), None));
    assert!(!exact_phase(true, true, Some(true), Some(true)));
    assert!(!exact_phase(true, true, None, Some(false)));
    assert!(!exact_phase(false, true, Some(false), None));
    assert!(exact_phase(false, true, None, None));
}
