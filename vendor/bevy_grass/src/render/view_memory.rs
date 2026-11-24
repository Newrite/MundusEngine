use bevy::app::App;
use bevy::ecs::prelude::*;
use bevy::render::{RenderApp, dedicated_memory::DedicatedGpuBudget, renderer::RenderQueue};

/// Use the host budget for per-view buffers.
pub fn set_grass_view_budget(app: &mut App, budget: DedicatedGpuBudget) {
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        render.insert_resource(ViewMemory(budget));
    }
}

#[derive(Resource)]
pub(super) struct ViewMemory(pub(super) DedicatedGpuBudget);

pub(super) fn fence_retired_views(memory: Option<Res<ViewMemory>>, queue: Res<RenderQueue>) {
    if let Some(memory) = memory {
        memory.0.fence_retired(&queue);
    }
}
