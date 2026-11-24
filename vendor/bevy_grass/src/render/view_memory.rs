//! The host's memory policy admits grass view backing and owns its charge.

use std::sync::{Arc, Mutex};

use bevy::app::App;
use bevy::ecs::prelude::*;
use bevy::render::RenderApp;
use bevy::render::renderer::RenderQueue;

/// A host reservation for the buffers of one grass view.
pub trait GrassViewAllocation: Send + Sync + 'static {
    /// The view created its GPU buffers.
    fn confirm(&mut self);

    /// The view stopped using the buffers. The charge is held until the queue fence.
    fn retire(&mut self);
}

/// Use the host's memory budget for per-view buffers.
///
/// The reservation owns its charge until dropped. `pressure` returns the byte
/// deficit after subtracting bytes that are already retiring. Install after the
/// grass plugin and before running the app.
pub fn set_grass_view_budget(
    app: &mut App,
    reserve: impl Fn(u64) -> Option<Box<dyn GrassViewAllocation>> + Send + Sync + 'static,
    pressure: impl Fn() -> u64 + Send + Sync + 'static,
) {
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        render.insert_resource(ViewMemory {
            reserve: Box::new(reserve),
            pressure: Box::new(pressure),
            retired: Arc::default(),
        });
    }
}

type Retirements = Arc<Mutex<Vec<Box<dyn GrassViewAllocation>>>>;
type Reserve = dyn Fn(u64) -> Option<Box<dyn GrassViewAllocation>> + Send + Sync;

#[derive(Resource)]
pub(super) struct ViewMemory {
    reserve: Box<Reserve>,
    pressure: Box<dyn Fn() -> u64 + Send + Sync>,
    retired: Retirements,
}

impl ViewMemory {
    pub(super) fn reserve(&self, bytes: u64) -> Option<ViewReservation> {
        Some(ViewReservation {
            allocation: Some((self.reserve)(bytes)?),
            retired: self.retired.clone(),
            bytes,
            confirmed: false,
        })
    }

    pub(super) fn pressure(&self) -> u64 {
        (self.pressure)()
    }
}

pub(super) struct ViewReservation {
    allocation: Option<Box<dyn GrassViewAllocation>>,
    retired: Retirements,
    pub(super) bytes: u64,
    confirmed: bool,
}

impl ViewReservation {
    pub(super) fn confirm(&mut self) {
        if !self.confirmed
            && let Some(allocation) = &mut self.allocation
        {
            allocation.confirm();
            self.confirmed = true;
        }
    }
}

impl Drop for ViewReservation {
    fn drop(&mut self) {
        if let Some(mut allocation) = self.allocation.take() {
            allocation.retire();
            self.retired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(allocation);
        }
    }
}

pub(super) fn fence_retired_views(memory: Option<Res<ViewMemory>>, queue: Res<RenderQueue>) {
    let Some(memory) = memory else { return };
    let retired = std::mem::take(
        &mut *memory
            .retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    if !retired.is_empty() {
        queue.on_submitted_work_done(move || drop(retired));
    }
}
