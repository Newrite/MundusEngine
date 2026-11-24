//! Room sun authority. Keep one exact direction under coverage preparation
//! and the newest runtime request that should follow it.

use bevy::prelude::*;
use mundus_world::Sun;

use super::Stream;
use crate::environment;

#[derive(Clone, Copy)]
enum Request {
    Authored(Sun),
    Runtime(Dir3),
}

impl Request {
    fn direction(self) -> [f32; 3] {
        match self {
            Self::Authored(sun) => sun.direction,
            Self::Runtime(direction) => direction.to_array(),
        }
    }
}

#[derive(Default)]
pub(super) struct SunUpdates {
    authored: Option<Sun>,
    runtime: Option<Dir3>,
    pending: Option<Request>,
    queued: Option<Dir3>,
}

impl SunUpdates {
    pub(super) fn new(authored: Option<Sun>) -> Self {
        Self {
            authored,
            ..Default::default()
        }
    }

    fn applied_direction(&self) -> Option<[f32; 3]> {
        Some(
            self.runtime
                .map_or(self.authored?.direction, |dir| dir.to_array()),
        )
    }

    pub(super) fn pending_authored(&self) -> bool {
        matches!(self.pending, Some(Request::Authored(_)))
    }

    pub(super) fn proposed_direction(&self) -> Option<[f32; 3]> {
        self.pending.map(Request::direction)
    }

    pub(super) fn request_authored(&mut self, sun: Sun) {
        self.pending = Some(Request::Authored(sun));
        self.queued = None;
    }

    fn request_runtime(&mut self, direction: Dir3) -> bool {
        let Some(applied) = self.applied_direction() else {
            return false;
        };
        match self.pending {
            Some(Request::Authored(_)) => return false,
            Some(Request::Runtime(pending)) => {
                self.queued = (pending != direction).then_some(direction);
            }
            None => {
                if applied != direction.to_array() {
                    self.pending = Some(Request::Runtime(direction));
                }
            }
        }
        true
    }

    fn published(&mut self, request: Request) {
        match request {
            Request::Authored(sun) => {
                self.authored = Some(sun);
                self.runtime = None;
            }
            Request::Runtime(direction) => self.runtime = Some(direction),
        }
        self.pending = self.queued.take().map(Request::Runtime);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SunMotionState {
    pub(crate) authored_direction: [f32; 3],
    pub(crate) applied_direction: [f32; 3],
    pub(crate) proposed_direction: Option<[f32; 3]>,
    pub(crate) revision: u64,
}

impl Stream {
    /// Request an ephemeral direction for a mounted room sun. Returns false
    /// while a committed authoring edit owns the next publication.
    pub(crate) fn request_sun_direction(&mut self, space: &str, direction: Dir3) -> bool {
        self.resident
            .get_mut(space)
            .is_some_and(|room| room.sun.is_some() && room.sun_updates.request_runtime(direction))
    }

    pub(crate) fn sun_motion_state(&self, space: &str) -> Option<SunMotionState> {
        let room = self.resident.get(space)?;
        room.sun?;
        let sun = &room.sun_updates;
        Some(SunMotionState {
            authored_direction: sun.authored?.direction,
            applied_direction: sun.applied_direction()?,
            proposed_direction: sun.proposed_direction(),
            revision: room.sun_revision,
        })
    }
}

/// Apply only the light state, leaving the resident root and draw leases current.
pub(crate) fn apply_sun_edits(
    mut stream: ResMut<Stream>,
    mut lights: Query<(&mut Transform, &mut DirectionalLight)>,
) {
    if !stream
        .resident
        .values()
        .any(|room| room.sun_updates.pending.is_some())
    {
        return;
    }
    let stream = &mut *stream;
    for (space, room) in &mut stream.resident {
        let Some(request) = room.sun_updates.pending else {
            continue;
        };
        let Some(entity) = room.sun else {
            continue;
        };
        let Ok((pose, light)) = lights.get_mut(entity) else {
            continue;
        };
        let direction = request.direction();
        if room
            .pages
            .as_ref()
            .is_some_and(|pages| !pages.sun_prepared(direction))
        {
            continue;
        }
        let started = std::time::Instant::now();
        let rotation = match request {
            Request::Authored(sun) => {
                let illuminance = sun.illuminance;
                light
                    .map_unchanged(|light| &mut light.illuminance)
                    .set_if_neq(illuminance);
                environment::sun_transform(&sun).rotation
            }
            Request::Runtime(direction) => {
                Transform::IDENTITY.looking_to(direction, Vec3::Y).rotation
            }
        };
        pose.map_unchanged(|pose| &mut pose.rotation)
            .set_if_neq(rotation);
        if let Some(pages) = &mut room.pages
            && let Some(current) = &mut pages.sun
        {
            current.direction = direction;
        }
        room.sun_updates.published(request);
        stream.revision += 1;
        room.sun_revision = stream.revision;
        match request {
            Request::Authored(sun) => info!(
                %space, ?entity, root = ?room.root, ?direction, illuminance = sun.illuminance,
                sun_revision = room.sun_revision, placement_revision = room.revision,
                apply_us = started.elapsed().as_micros(), "authored sun applied"
            ),
            Request::Runtime(_) => trace!(
                %space, ?entity, ?direction, sun_revision = room.sun_revision,
                "runtime sun direction published"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_authored_sun_edit_supersedes_runtime_motion_without_changing_its_source_early() {
        let authored = Sun {
            direction: [1., -1., 0.],
            color: [1.; 3],
            illuminance: 100.,
            shadows: true,
            shadow_distance: 100.,
        };
        let mut updates = SunUpdates::new(Some(authored));
        assert!(updates.request_runtime(Dir3::NEG_X));
        assert!(updates.request_runtime(Dir3::Z));
        assert_eq!(updates.proposed_direction(), Some(Dir3::NEG_X.to_array()));
        let current = updates.pending.unwrap();
        updates.published(current);
        assert_eq!(updates.proposed_direction(), Some(Dir3::Z.to_array()));
        assert_eq!(updates.authored, Some(authored));
        let edited = Sun {
            illuminance: 200.,
            ..authored
        };
        updates.request_authored(edited);
        assert!(!updates.request_runtime(Dir3::Y));
        assert_eq!(updates.applied_direction(), Some(Dir3::NEG_X.to_array()));
        assert_eq!(updates.authored, Some(authored));
        let edit = updates.pending.unwrap();
        updates.published(edit);
        assert_eq!(updates.applied_direction(), Some(edited.direction));
        assert_eq!(updates.authored, Some(edited));
        assert!(updates.pending.is_none());
    }
}
