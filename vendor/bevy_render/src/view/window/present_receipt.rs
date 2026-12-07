//! An opt-in receipt for a camera's final draw to an acquired primary window image.

use std::sync::{Arc, Mutex, atomic::AtomicBool};

use bevy_app::{App, Plugin};
use bevy_ecs::{entity::EntityHashMap, prelude::*};
use bevy_platform::time::Instant;

use crate::{
    RenderApp,
    extract_component::{ExtractComponent, ExtractComponentPlugin},
    render_resource::TextureViewId,
};

/// Enables exact camera-to-primary-surface handoff receipts.
pub struct WindowPresentPlugin;

impl Plugin for WindowPresentPlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins((
            ExtractComponentPlugin::<WindowPresentRequest>::default(),
            ExtractComponentPlugin::<WindowPresentOverlay>::default(),
        ));
        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            render_app.init_resource::<WindowPresentDraws>();
        }
    }
}

/// Marks a camera that composites over the named camera's intermediate color
/// image without replacing its scene. Attach it only to an overlay that loads
/// that image and keeps the base camera's scene in the composition.
#[derive(Clone, Copy, Component, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct WindowPresentOverlay(pub Entity);

/// The encoded final blit to the window. An overlay can preserve an existing
/// witness only if it actually loads the same output and blits the same source.
#[derive(Clone, Copy)]
pub struct WindowPresentOutput {
    /// Acquired window color view written by the blit.
    pub surface: TextureViewId,
    /// Intermediate color view sampled by the blit.
    pub source: TextureViewId,
    /// Camera's index among the extracted cameras for this normalized target.
    pub target_camera_index: usize,
    /// Base camera of a declared overlay, when the output attachment was loaded.
    pub overlay_of: Option<Entity>,
}

/// Attach to the camera whose current final output should reach the primary window.
/// Keep a clone to receive the result across pipelined main and render worlds.
#[derive(Clone, Component, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct WindowPresentRequest {
    window: Entity,
    token: u64,
    gate_output: bool,
    covered_frame: Option<Arc<AtomicBool>>,
    state: Arc<Mutex<RequestState>>,
}

enum RequestState {
    Pending,
    Presented(WindowPresentReceipt),
    Taken,
    Cancelled,
}

/// The primary swapchain image was handed to the presentation queue. The
/// timestamps bracket the handoff call. Display timing is platform-owned.
#[derive(Clone, Copy, Debug)]
pub struct WindowPresentReceipt {
    /// Main-world camera entity.
    pub camera: Entity,
    /// Main-world primary window entity.
    pub window: Entity,
    /// The caller's readiness token.
    pub token: u64,
    /// The application frame extracted for this render.
    pub render_frame: u32,
    /// Time immediately before the surface handoff.
    pub before: Instant,
    /// Time immediately after the surface handoff.
    pub after: Instant,
}

impl WindowPresentRequest {
    /// Create a pending request for a primary window and a caller-chosen token.
    pub fn new(window: Entity, token: u64) -> Self {
        Self {
            window,
            token,
            gate_output: false,
            covered_frame: None,
            state: Arc::new(Mutex::new(RequestState::Pending)),
        }
    }

    /// Withhold final window output while the attached request is unapproved.
    /// The camera continues rendering into its intermediate targets.
    pub fn gate_output(mut self) -> Self {
        self.gate_output = true;
        self
    }

    /// Whether final output requires approval while this request is pending.
    pub fn gates_output(&self) -> bool {
        self.gate_output
    }

    /// Pace covered render graphs by GPU completion while this request holds
    /// the output of the only window. Opt in when the graph's offscreen views
    /// can advance together with the held camera.
    ///
    /// Render preparation continues on every update. An approved output frame
    /// can always render and present, even with a covered frame in flight.
    pub fn pace_covered_frames(mut self) -> Self {
        self.covered_frame = Some(Arc::default());
        self.gate_output()
    }

    pub(crate) fn covered_frame(&self) -> Option<Arc<AtomicBool>> {
        self.covered_frame
            .as_ref()
            .filter(|_| self.pending())
            .cloned()
    }

    /// Cancel a request, including copies already extracted to the render world.
    pub fn cancel(&self) {
        *self.state.lock().unwrap() = RequestState::Cancelled;
    }

    /// Take a completed handoff receipt once. A pending request stays armed.
    pub fn take(&self) -> Option<WindowPresentReceipt> {
        let mut state = self.state.lock().unwrap();
        let RequestState::Presented(receipt) = *state else {
            return None;
        };
        *state = RequestState::Taken;
        Some(receipt)
    }

    fn pending(&self) -> bool {
        matches!(*self.state.lock().unwrap(), RequestState::Pending)
    }

    fn presented(&self) -> bool {
        matches!(
            *self.state.lock().unwrap(),
            RequestState::Presented(_) | RequestState::Taken
        )
    }
}

pub(crate) struct WindowDraw {
    camera: Entity,
    surface: TextureViewId,
    source: TextureViewId,
    last_target_camera_index: usize,
    render_frame: u32,
    request: WindowPresentRequest,
}

impl WindowDraw {
    pub(crate) fn finish(self, before: Instant, after: Instant) {
        let mut state = self.request.state.lock().unwrap();
        if matches!(*state, RequestState::Pending) {
            *state = RequestState::Presented(WindowPresentReceipt {
                camera: self.camera,
                window: self.request.window,
                token: self.request.token,
                render_frame: self.render_frame,
                before,
                after,
            });
        }
    }
}

/// Render-graph tracking for successful final camera output draws. Each window
/// can have one final output witness per render frame.
#[derive(Default, Resource)]
pub struct WindowPresentDraws {
    approvals: EntityHashMap<(u32, WindowPresentRequest)>,
    draws: EntityHashMap<WindowDraw>,
}

impl WindowPresentDraws {
    pub(crate) fn clear(&mut self) {
        self.approvals.clear();
        self.draws.clear();
    }

    /// Approve the exact extracted request during this render frame's preparation.
    /// The final output system consumes approvals only for their camera and frame.
    pub fn approve(&mut self, camera: Entity, frame: u32, request: &WindowPresentRequest) {
        if request.pending() {
            self.approvals.insert(camera, (frame, request.clone()));
        }
    }

    /// Whether an attached window request permits this camera's final output.
    pub fn allows_output(
        &self,
        window: Entity,
        camera: Entity,
        frame: u32,
        request: &WindowPresentRequest,
    ) -> bool {
        !request.gates_output()
            || (window == request.window
                && (request.presented() || self.approved(camera, frame, request)))
    }

    fn approved(&self, camera: Entity, frame: u32, request: &WindowPresentRequest) -> bool {
        self.approvals
            .get(&camera)
            .is_some_and(|(approved_frame, approved)| {
                frame == *approved_frame
                    && Arc::ptr_eq(&approved.state, &request.state)
                    && request.pending()
            })
    }

    /// Record a final output draw after its pass has actually been encoded.
    /// A later draw supersedes the witness unless it composites over that
    /// exact camera, source and surface in the same frame. The camera must
    /// immediately follow the last witnessed writer on this target because a
    /// camera can change the intermediate image without writing to the window.
    pub fn record(
        &mut self,
        window: Entity,
        camera: Option<Entity>,
        frame: u32,
        output: WindowPresentOutput,
        request: Option<&WindowPresentRequest>,
    ) {
        if self.approvals.is_empty() {
            return;
        }
        if let Some(camera) = camera
            && let Some(request) = request
            && request.window == window
            && self.approved(camera, frame, request)
        {
            self.draws.insert(
                window,
                WindowDraw {
                    camera,
                    surface: output.surface,
                    source: output.source,
                    last_target_camera_index: output.target_camera_index,
                    render_frame: frame,
                    request: request.clone(),
                },
            );
        } else if let Some(draw) = self.draws.get_mut(&window) {
            if output.overlay_of == Some(draw.camera)
                && output.surface == draw.surface
                && output.source == draw.source
                && frame == draw.render_frame
                && draw.last_target_camera_index.checked_add(1) == Some(output.target_camera_index)
            {
                draw.last_target_camera_index = output.target_camera_index;
                bevy_log::trace!(
                    ?window, base = ?draw.camera, overlay = ?camera, frame,
                    surface = ?output.surface, source = ?output.source,
                    "Retained window present witness through shared color composition"
                );
            } else {
                self.draws.remove(&window);
            }
        }
    }

    /// Discard a witness if a pass cleared the surface without encoding a blit.
    pub fn invalidate(&mut self, window: Entity) {
        self.draws.remove(&window);
    }

    pub(crate) fn take(
        &mut self,
        window: Entity,
        primary: bool,
        acquired_view: Option<TextureViewId>,
    ) -> Option<WindowDraw> {
        self.draws
            .remove(&window)
            .filter(|draw| primary && acquired_view == Some(draw.surface) && draw.request.pending())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(surface: TextureViewId) -> WindowPresentOutput {
        WindowPresentOutput {
            surface,
            source: TextureViewId::new(),
            target_camera_index: 0,
            overlay_of: None,
        }
    }

    #[test]
    fn only_the_matching_primary_surface_handoff_completes_once() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let window = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let surface = TextureViewId::new();
        let request = WindowPresentRequest::new(window, 7);
        let mut draws = WindowPresentDraws::default();
        draws.approve(camera, 1, &request);
        for (primary, view) in [
            (false, Some(surface)),
            (true, None),
            (true, Some(TextureViewId::new())),
        ] {
            draws.record(window, Some(camera), 1, output(surface), Some(&request));
            assert!(draws.take(window, primary, view).is_none());
            assert!(request.take().is_none());
        }
        draws.record(other, Some(camera), 1, output(surface), Some(&request));
        assert!(draws.take(other, true, Some(surface)).is_none());
        draws.record(window, Some(camera), 1, output(surface), Some(&request));
        draws.record(window, Some(other), 1, output(surface), None);
        assert!(draws.take(window, true, Some(surface)).is_none());
        draws.record(window, Some(camera), 1, output(surface), Some(&request));
        draws.clear();
        assert!(draws.take(window, true, Some(surface)).is_none());
        draws.approve(camera, 2, &request);
        draws.record(window, Some(camera), 2, output(surface), Some(&request));
        let now = Instant::now();
        draws
            .take(window, true, Some(surface))
            .unwrap()
            .finish(now, now);
        let receipt = request.take().unwrap();
        assert_eq!(
            (receipt.camera, receipt.window, receipt.token),
            (camera, window, 7)
        );
        assert_eq!(receipt.render_frame, 2);
        draws.record(window, Some(camera), 2, output(surface), Some(&request));
        assert!(draws.take(window, true, Some(surface)).is_none());
        assert!(request.take().is_none());
    }

    #[test]
    fn matching_overlay_keeps_the_qualified_scene_receipt() {
        let mut world = World::new();
        let base = world.spawn_empty().id();
        let overlay = world.spawn_empty().id();
        let final_overlay = world.spawn_empty().id();
        let window = world.spawn_empty().id();
        let surface = TextureViewId::new();
        let initial = output(surface);
        let composition = WindowPresentOutput {
            target_camera_index: 1,
            overlay_of: Some(base),
            ..initial
        };
        let request = WindowPresentRequest::new(window, 9);
        let mut draws = WindowPresentDraws::default();
        draws.approve(base, 4, &request);

        draws.record(window, Some(overlay), 4, composition, None);
        assert!(draws.take(window, true, Some(surface)).is_none());

        for output in [
            initial,
            WindowPresentOutput {
                overlay_of: Some(overlay),
                ..composition
            },
            WindowPresentOutput {
                source: TextureViewId::new(),
                ..composition
            },
            WindowPresentOutput {
                surface: TextureViewId::new(),
                ..composition
            },
        ] {
            draws.record(window, Some(base), 4, initial, Some(&request));
            draws.record(window, Some(overlay), 4, output, None);
            assert!(draws.take(window, true, Some(surface)).is_none());
        }

        draws.record(window, Some(base), 4, initial, Some(&request));
        draws.record(window, Some(overlay), 5, composition, None);
        assert!(draws.take(window, true, Some(surface)).is_none());

        draws.record(window, Some(base), 4, initial, Some(&request));
        draws.invalidate(window);
        assert!(draws.take(window, true, Some(surface)).is_none());

        draws.record(window, Some(base), 4, initial, Some(&request));
        draws.record(window, Some(overlay), 4, composition, None);
        draws.record(
            window,
            Some(final_overlay),
            4,
            WindowPresentOutput {
                target_camera_index: 2,
                ..composition
            },
            None,
        );
        let now = Instant::now();
        draws
            .take(window, true, Some(surface))
            .unwrap()
            .finish(now, now);
        let receipt = request.take().unwrap();
        assert_eq!(
            (
                receipt.camera,
                receipt.window,
                receipt.token,
                receipt.render_frame
            ),
            (base, window, 9, 4)
        );
    }

    #[test]
    fn an_intermediate_only_camera_blocks_a_later_overlay_witness() {
        let mut world = World::new();
        let base = world.spawn_empty().id();
        let overlay = world.spawn_empty().id();
        let window = world.spawn_empty().id();
        let surface = TextureViewId::new();
        let initial = output(surface);
        let request = WindowPresentRequest::new(window, 10);
        let mut draws = WindowPresentDraws::default();
        draws.approve(base, 4, &request);

        draws.record(window, Some(base), 4, initial, Some(&request));
        // Index 1 rendered to the intermediate image without a final blit.
        draws.record(
            window,
            Some(overlay),
            4,
            WindowPresentOutput {
                target_camera_index: 2,
                overlay_of: Some(base),
                ..initial
            },
            None,
        );
        assert!(draws.take(window, true, Some(surface)).is_none());

        // With no later blit, the base draw is still the actual window output.
        draws.record(window, Some(base), 4, initial, Some(&request));
        let now = Instant::now();
        draws
            .take(window, true, Some(surface))
            .unwrap()
            .finish(now, now);
        assert_eq!(request.take().unwrap().camera, base);
    }

    #[test]
    fn cancellation_fences_an_extracted_request() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let window = world.spawn_empty().id();
        let surface = TextureViewId::new();
        let request = WindowPresentRequest::new(window, 8);
        let mut draws = WindowPresentDraws::default();
        draws.approve(camera, 2, &request);
        draws.record(window, Some(camera), 2, output(surface), Some(&request));
        let draw = draws.take(window, true, Some(surface)).unwrap();
        request.cancel();
        let now = Instant::now();
        draw.finish(now, now);
        assert!(request.take().is_none());
    }

    #[test]
    fn gated_output_requires_this_camera_frame_and_request() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let window = world.spawn_empty().id();
        let other_camera = world.spawn_empty().id();
        let request = WindowPresentRequest::new(window, 1).gate_output();
        let replacement = WindowPresentRequest::new(window, 1).gate_output();
        let mut draws = WindowPresentDraws::default();
        assert!(!draws.allows_output(window, camera, 2, &request));
        draws.approve(camera, 2, &request);
        assert!(!draws.allows_output(window, camera, 1, &request));
        assert!(!draws.allows_output(window, other_camera, 2, &request));
        assert!(!draws.allows_output(window, camera, 2, &replacement));
        assert!(draws.allows_output(window, camera, 2, &request));
        draws.clear();
        assert!(!draws.allows_output(window, camera, 2, &request));
    }
}
