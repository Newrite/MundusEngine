//! Opt-in GPU completion for an approved camera's final draw into an Image.

use std::sync::{Arc, Mutex};

use bevy_asset::AssetId;
use bevy_ecs::prelude::*;
use bevy_image::Image;
use bevy_platform::time::Instant;

use crate::render_resource::TextureViewId;

/// A one-shot receipt for the actual Image output of the approved render frame.
pub struct ImageOutputReceipt {
    /// Main-world camera identity.
    pub camera: Entity,
    /// Destination image identity.
    pub image: AssetId<Image>,
    /// Extracted application frame of the draw.
    pub render_frame: u32,
    /// The caller's readiness generation for this frame.
    pub generation: u64,
    /// Time the final draw was encoded.
    pub encoded: Instant,
    /// Time its GPU completion callback ran.
    pub completed: Instant,
}

enum State {
    Pending,
    Encoded,
    Complete(ImageOutputReceipt),
    Taken,
}

/// A CPU-side receiver retained across main and render worlds.
#[derive(Clone)]
pub struct ImageOutputRequest {
    camera: Entity,
    image: AssetId<Image>,
    state: Arc<Mutex<State>>,
}

impl ImageOutputRequest {
    /// Request completion from a specific camera and Image.
    pub fn new(camera: Entity, image: AssetId<Image>) -> Self {
        Self {
            camera,
            image,
            state: Arc::new(Mutex::new(State::Pending)),
        }
    }

    /// Take the GPU-completed receipt once.
    pub fn take(&self) -> Option<ImageOutputReceipt> {
        let mut state = self.state.lock().unwrap();
        if !matches!(*state, State::Complete(_)) {
            return None;
        }
        let State::Complete(receipt) = std::mem::replace(&mut *state, State::Taken) else {
            unreachable!();
        };
        Some(receipt)
    }
}

struct Approval {
    request: ImageOutputRequest,
    frame: u32,
    generation: u64,
    view: TextureViewId,
}

/// An opt-in witness for the final output pass of one camera.
#[derive(Default, Resource)]
pub struct ImageOutputDraws(Option<Approval>);

impl ImageOutputDraws {
    /// Approve the exact frame and the Image asset's current GPU view.
    pub fn approve(
        &mut self,
        request: &ImageOutputRequest,
        frame: u32,
        generation: u64,
        view: TextureViewId,
    ) -> bool {
        if !matches!(*request.state.lock().unwrap(), State::Pending) {
            return false;
        }
        self.0 = Some(Approval {
            request: request.clone(),
            frame,
            generation,
            view,
        });
        true
    }

    /// Return a completion callback for a draw to the Image's own view.
    /// Attach the callback to the encoder that recorded that draw.
    pub fn record(
        &mut self,
        camera: Entity,
        image: AssetId<Image>,
        frame: u32,
        view: TextureViewId,
    ) -> Option<impl FnOnce() + Send + use<>> {
        let approved = self.0.as_ref()?;
        if approved.request.camera != camera
            || approved.request.image != image
            || approved.frame != frame
            || approved.view != view
        {
            return None;
        }
        let Approval {
            request,
            generation,
            ..
        } = self.0.take()?;
        {
            let mut state = request.state.lock().unwrap();
            if !matches!(*state, State::Pending) {
                return None;
            }
            *state = State::Encoded;
        }
        let encoded = Instant::now();
        Some(move || {
            *request.state.lock().unwrap() = State::Complete(ImageOutputReceipt {
                camera,
                image,
                render_frame: frame,
                generation,
                encoded,
                completed: Instant::now(),
            });
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_asset::Assets;

    #[test]
    fn completion_requires_this_camera_frame_image_and_actual_output_view() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let other_camera = world.spawn_empty().id();
        let mut images = Assets::default();
        let image = images.add(Image::default());
        let other_image = images.add(Image::default());
        let view = TextureViewId::new();
        let redirected_view = TextureViewId::new();
        let request = ImageOutputRequest::new(camera, image.id());
        let mut draws = ImageOutputDraws::default();
        assert!(draws.approve(&request, 4, 7, view));
        for (camera, image, frame, view) in [
            (other_camera, image.id(), 4, view),
            (camera, other_image.id(), 4, view),
            (camera, image.id(), 5, view),
            (camera, image.id(), 4, redirected_view),
        ] {
            assert!(draws.record(camera, image, frame, view).is_none());
        }
        let complete = draws.record(camera, image.id(), 4, view).unwrap();
        assert!(request.take().is_none());
        assert!(!draws.approve(&request, 5, 7, view));
        complete();
        let receipt = request.take().unwrap();
        assert_eq!(receipt.camera, camera);
        assert_eq!(receipt.image, image.id());
        assert_eq!((receipt.render_frame, receipt.generation), (4, 7));
        assert!(request.take().is_none());
    }
}
