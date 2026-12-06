use bevy::{
    core_pipeline::{
        core_3d::Opaque3d,
        deferred::{AlphaMask3dDeferred, Opaque3dDeferred},
        prepass::{AlphaMask3dPrepass, Opaque3dPrepass, OpaqueNoLightmap3dBatchSetKey},
    },
    ecs::system::SystemParam,
    pbr::PendingPrepassMeshMaterialQueues,
    prelude::*,
    render::{
        render_phase::{BinnedPhaseItem, BinnedRenderPhase, ViewBinnedRenderPhases},
        render_resource::{CachedRenderPipelineId, PipelineCache},
        view::RetainedViewEntity,
    },
};

use super::{Availability, Status};

/// The prepass owners for this camera. Only requested diagnostic frames inspect
/// their queues, and each bin is inspected through its existing pipeline key.
#[derive(SystemParam)]
pub(super) struct IdSource<'w> {
    forward: Res<'w, ViewBinnedRenderPhases<Opaque3dPrepass>>,
    forward_mask: Res<'w, ViewBinnedRenderPhases<AlphaMask3dPrepass>>,
    deferred: Res<'w, ViewBinnedRenderPhases<Opaque3dDeferred>>,
    deferred_mask: Res<'w, ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    pending_materials: Res<'w, PendingPrepassMeshMaterialQueues>,
    main: Res<'w, ViewBinnedRenderPhases<Opaque3d>>,
}

impl IdSource<'_> {
    pub(super) fn ready(
        &self,
        cache: &PipelineCache,
        view: &RetainedViewEntity,
        deferred: bool,
    ) -> Result<(), Availability> {
        if self
            .pending_materials
            .get(view)
            .is_some_and(|queue| !queue.current_frame.is_empty())
        {
            return Err(Availability::pending(
                "current camera prepass is waiting for mesh or material inputs",
            ));
        }
        let mut ready = |id| match crate::stream::pipeline_ready(cache, id) {
            Ok(true) => Ok(()),
            Ok(false) => Err(Availability::pending(
                "current camera placement prepass pipeline is preparing",
            )),
            Err(_) => Err(Availability::new(
                Status::Failed,
                Some("current camera placement prepass pipeline failed"),
            )),
        };
        check_phase(self.forward.get(view), &mut ready)?;
        check_phase(self.forward_mask.get(view), &mut ready)?;
        if deferred {
            check_phase(self.deferred.get(view), &mut ready)?;
            check_phase(self.deferred_mask.get(view), &mut ready)?;
        }
        Ok(())
    }

    pub(super) fn draws_aperture(
        &self,
        cache: &PipelineCache,
        view: &RetainedViewEntity,
        aperture: Entity,
    ) -> bool {
        self.main
            .get(view)
            .and_then(|phase| phase.queued_batch(aperture.into()))
            .is_some_and(|key| cache.get_render_pipeline(key.pipeline).is_some())
    }
}

fn check_phase<P>(
    phase: Option<&BinnedRenderPhase<P>>,
    mut ready: impl FnMut(CachedRenderPipelineId) -> Result<(), Availability>,
) -> Result<(), Availability>
where
    P: BinnedPhaseItem<BatchSetKey = OpaqueNoLightmap3dBatchSetKey>,
{
    let phase = phase.ok_or(Availability::pending(
        "current camera placement prepass is not queued",
    ))?;
    let batches = phase
        .multidrawable_meshes
        .keys()
        .chain(phase.batchable_meshes.keys().map(|(key, _)| key))
        .chain(phase.unbatchable_meshes.keys().map(|(key, _)| key))
        .chain(phase.non_mesh_items.keys().map(|(key, _)| key))
        .chain(
            phase
                .external_entities()
                .filter_map(|entity| phase.queued_batch(entity)),
        );
    for key in batches {
        if key.pipeline != CachedRenderPipelineId::INVALID {
            ready(key.pipeline)?;
        }
    }
    Ok(())
}
