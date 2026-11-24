use bevy::app::App;
use bevy::ecs::prelude::*;
use bevy::render::{RenderApp, dedicated_memory::DedicatedGpuBudget, renderer::RenderQueue};

/// Use the host vegetation budget for shared source and per-view buffers.
pub fn set_grass_budget(app: &mut App, budget: DedicatedGpuBudget) {
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        render.insert_resource(GrassMemory(budget));
    }
}

#[derive(Resource)]
pub(super) struct GrassMemory(pub(super) DedicatedGpuBudget);

pub(super) fn fence_retired_grass(memory: Option<Res<GrassMemory>>, queue: Res<RenderQueue>) {
    if let Some(memory) = memory {
        memory.0.fence_retired(&queue);
    }
}
