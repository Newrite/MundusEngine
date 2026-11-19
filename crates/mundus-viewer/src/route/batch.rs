use std::sync::{Arc, Mutex};

use bevy::{
    core_pipeline::core_3d::Opaque3d,
    prelude::*,
    render::{
        Render, RenderApp, RenderSystems, render_phase::ViewBinnedRenderPhases,
        render_resource::PipelineCache, sync_world::MainEntity,
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Batch {
    camera: Entity,
    mesh: AssetId<Mesh>,
    placements: [Entity; 2],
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
        placements: [Entity; 2],
    ) -> Option<usize> {
        let mut state = self.0.lock().ok()?;
        let requested = Batch {
            camera,
            mesh,
            placements,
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
    pipelines: Res<PipelineCache>,
) {
    let Ok(mut state) = probe.0.lock() else {
        return;
    };
    let Some(request) = state
        .requested
        .filter(|_| state.observed_instances.is_none())
    else {
        return;
    };
    // The viewer cameras use direct drawing. Bevy places these instances in
    // a single batchable bin keyed by pipeline, material binding and mesh.
    state.observed_instances = phases.iter().find_map(|(view, phase)| {
        if view.main_entity.id() != request.camera || view.auxiliary_entity.is_some() {
            return None;
        }
        phase
            .batchable_meshes
            .iter()
            .find_map(|((batch, bin), items)| {
                (bin.asset_id == request.mesh.untyped()
                    && pipelines.get_render_pipeline(batch.pipeline).is_some()
                    && request
                        .placements
                        .iter()
                        .all(|entity| items.entities().contains_key(&MainEntity::from(*entity))))
                .then_some(items.entities().len())
            })
    });
}
