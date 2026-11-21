use std::sync::{Arc, Mutex};

use bevy::{
    core_pipeline::core_3d::Opaque3d,
    pbr::StaticMeshInstanceBuffers,
    prelude::*,
    render::{
        Render, RenderApp, RenderSystems, render_phase::ViewBinnedRenderPhases,
        render_resource::PipelineCache, sync_world::MainEntity,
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
    ) -> Option<usize> {
        let mut state = self.0.lock().ok()?;
        let requested = Batch { camera, mesh, draw };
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
    if std::env::var_os("MUNDUS_PORTAL_LAB_LEGACY_MESH_GATE").is_some() {
        app.insert_resource(super::LegacyMeshGate);
        info!("portal_mesh_gate_witness legacy=true");
    } else {
        info!("portal_mesh_gate_witness legacy=false");
    }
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
    state.observed_instances = phases.iter().find_map(|(view, phase)| {
        if view.main_entity.id() != request.camera || view.auxiliary_entity.is_some() {
            return None;
        }
        let placements = match request.draw {
            Draw::Automatic(placements) => placements,
            Draw::Static { entity, visible } => {
                let entity = MainEntity::from(entity);
                let count = buffers.instance_count(entity, request.mesh)?;
                let mut matching = phase.unbatchable_meshes.iter().filter(|((_, bin), items)| {
                    bin.asset_id == request.mesh.untyped() && items.entities.contains_key(&entity)
                });
                return match (visible, matching.next()) {
                    (true, Some(((batch, _), _)))
                        if pipelines.get_render_pipeline(batch.pipeline).is_some() =>
                    {
                        Some(count as usize)
                    }
                    (false, None) => Some(count as usize),
                    _ => None,
                };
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
