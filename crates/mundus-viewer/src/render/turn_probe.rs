use super::Surface;
use bevy::{
    diagnostic::FrameCount,
    pbr::{PendingMeshMaterialQueues, SpecializedMaterialPipelineCache},
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        camera::DirtySpecializations,
        view::{ExtractedView, RetainedViewEntity, visibility::RenderVisibleEntities},
    },
};
use std::fmt::Write;
use tracy_client::Client;

#[derive(Default, Resource)]
struct Probe {
    camera: Option<Entity>,
    cache_before: usize,
}

pub(crate) fn install(app: &mut App) {
    app.sub_app_mut(RenderApp)
        .init_resource::<Probe>()
        .add_systems(ExtractSchedule, extract_main_camera)
        .add_systems(
            Render,
            (
                sample_before
                    .after(RenderSystems::CreateViews)
                    .before(RenderSystems::Specialize),
                emit_after
                    .after(RenderSystems::Specialize)
                    .before(RenderSystems::Queue),
            ),
        );
}

fn extract_main_camera(surface: Extract<Option<Res<Surface>>>, mut probe: ResMut<Probe>) {
    probe.camera = surface.as_ref().map(|s| s.main_camera);
}

fn sample_before(mut probe: ResMut<Probe>, cache: Res<SpecializedMaterialPipelineCache>) {
    if let Some(camera) = probe.camera {
        let key = RetainedViewEntity::new(camera.into(), None, 0);
        probe.cache_before = cache.get(&key).map_or(0, |entries| entries.len());
    }
}

fn emit_after(
    frame: Res<FrameCount>,
    probe: Res<Probe>,
    views: Query<(&ExtractedView, &RenderVisibleEntities)>,
    dirty: Res<DirtySpecializations>,
    cache: Res<SpecializedMaterialPipelineCache>,
    pending: Res<PendingMeshMaterialQueues>,
    mut line: Local<String>,
) {
    if !Client::is_connected() {
        return;
    }
    let (Some(camera), Some(client)) = (probe.camera, Client::running()) else {
        return;
    };
    let key = RetainedViewEntity::new(camera.into(), None, 0);
    let Some((_, visible)) = views
        .iter()
        .find(|(view, _)| view.retained_view_entity == key)
    else {
        return;
    };
    let (visible, added, removed) = visible.get::<Mesh3d>().map_or((0, 0, 0), |set| {
        (
            set.entities_cpu_culling.len() + set.entities_gpu_culling.len(),
            set.added_entities.len(),
            set.removed_entities.len(),
        )
    });
    let cache_after = cache.get(&key).map_or(0, |entries| entries.len());
    // Specialization has rotated last frame's retries into prev_frame. Queue can still add retries later.
    let (retry_in, pending_after_spec) = pending
        .get(&key)
        .map_or((0, 0), |q| (q.prev_frame.len(), q.current_frame.len()));
    line.clear();
    line.reserve(512);
    write!(
        line, "render.main_specialization frame={} camera={} visible={visible} added={added} removed={removed} dirty={} dirty_removed={} wipe={} cache_before={} cache_after={cache_after} retry_in={retry_in} pending_after_spec={pending_after_spec}",
        frame.0, camera.to_bits(), dirty.changed_renderables.len(), dirty.removed_renderables.len(),
        u8::from(dirty.must_wipe_specializations_for_view(key)), probe.cache_before,
    ).expect("writing to a String");
    client.message(&line, 0);
}
