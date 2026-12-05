use std::collections::VecDeque;

use bevy::prelude::*;

pub(crate) fn parse_pixel(value: &str) -> Result<UVec2, &'static str> {
    let parse = || {
        let (x, y) = value.split_once(',')?;
        Some(UVec2::new(x.parse().ok()?, y.parse().ok()?))
    };
    parse().ok_or("--pick-pixel expects X,Y as unsigned physical pixel coordinates")
}

#[derive(Clone, Copy)]
pub(super) struct PixelRequest {
    pub(super) id: usize,
    pub(super) pixel: UVec2,
}

#[derive(Resource)]
pub(crate) struct ScriptedPicks {
    queue: VecDeque<PixelRequest>,
    allowed: bool,
    failure: Option<String>,
}

impl ScriptedPicks {
    pub(crate) fn new(pixels: Vec<UVec2>) -> Self {
        Self {
            queue: pixels
                .into_iter()
                .enumerate()
                .map(|(index, pixel)| PixelRequest {
                    id: index + 1,
                    pixel,
                })
                .collect(),
            allowed: false,
            failure: None,
        }
    }

    pub(crate) fn pause(&mut self) {
        self.allowed = false;
    }

    /// The capture opens the queue after its current view and fixture settle.
    pub(crate) fn allow(&mut self) -> Result<bool, &str> {
        if let Some(reason) = &self.failure {
            return Err(reason);
        }
        self.allowed = true;
        Ok(self.queue.is_empty())
    }

    pub(crate) fn waiting_for(&self) -> Option<(usize, UVec2)> {
        self.queue
            .front()
            .map(|request| (request.id, request.pixel))
    }

    pub(super) fn next(&self) -> Option<PixelRequest> {
        self.queue.front().copied().filter(|_| self.allowed)
    }

    pub(super) fn finish(&mut self) {
        self.queue.pop_front();
    }

    pub(super) fn fail(&mut self, reason: String) {
        self.allowed = false;
        self.failure = Some(reason);
    }
}
