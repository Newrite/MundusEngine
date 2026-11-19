use glam::{Quat, Vec3};
use serde::{Deserialize, Serialize};

use crate::{WorldError, invalid};

/// A rigid pose in the containing space. Rotation is a unit quaternion in XYZW order.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pose {
    pub translation: [f32; 3],
    pub rotation: [f32; 4],
}

impl Pose {
    pub const IDENTITY: Self = Self {
        translation: [0.0; 3],
        rotation: [0.0, 0.0, 0.0, 1.0],
    };

    pub(crate) fn position(self) -> Vec3 {
        Vec3::from_array(self.translation)
    }

    pub(crate) fn orientation(self) -> Quat {
        Quat::from_array(self.rotation).normalize()
    }

    pub(crate) fn is_valid(self) -> bool {
        let rotation = Quat::from_array(self.rotation);
        self.position().is_finite() && (rotation.length_squared() - 1.0).abs() <= 1e-4
    }

    fn local_position(self, point: Vec3) -> Vec3 {
        self.orientation().conjugate() * (point - self.position())
    }

    pub(crate) fn space_position(self, local: Vec3) -> Vec3 {
        self.position() + self.orientation() * local
    }
}

/// The endpoint lies in its local XY plane, with +Z pointing into its space.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PortalEndpoint {
    pub space: String,
    pub pose: Pose,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Portal {
    pub id: String,
    pub a: PortalEndpoint,
    pub b: PortalEndpoint,
    /// Half size of the opening in the surrounding structural geometry.
    pub frame_half_size: [f32; 2],
    /// Traversable opening within the structural frame.
    pub half_size: [f32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PortalCrossing<'a> {
    pub destination_space: &'a str,
    /// Final pose with the portion of motion beyond the plane preserved.
    pub pose: Pose,
    /// Segment/plane intersection in the source space.
    pub intersection: [f32; 3],
}

impl Portal {
    pub fn endpoints(&self, source_space: &str) -> Option<(&PortalEndpoint, &PortalEndpoint)> {
        if self.a.space == source_space {
            return Some((&self.a, &self.b));
        }
        if self.b.space == source_space {
            return Some((&self.b, &self.a));
        }
        None
    }

    /// Map an arbitrary pose for a destination view or a completed crossing.
    pub fn map_pose(&self, source_space: &str, pose: Pose) -> Option<Pose> {
        let (source, destination) = self.endpoints(source_space)?;
        transform_pose(source.pose, destination.pose, pose)
    }

    /// Traverse when the segment enters local −Z through the rectangle.
    ///
    /// Ending exactly on the plane defers traversal until the next movement into −Z.
    /// For a frame's readiness check and once-per-frame guard, use the caller's state.
    pub fn crossing(
        &self,
        source_space: &str,
        previous: [f32; 3],
        current: Pose,
    ) -> Option<PortalCrossing<'_>> {
        if !valid_half_size(self.frame_half_size) || !self.fits_frame(self.half_size) {
            return None;
        }
        self.crossing_in(source_space, previous, current, self.half_size)
    }

    /// Test against the structural rectangle, including any closed part of the opening.
    pub fn frame_crossing(
        &self,
        source_space: &str,
        previous: [f32; 3],
        current: Pose,
    ) -> Option<PortalCrossing<'_>> {
        self.crossing_in(source_space, previous, current, self.frame_half_size)
    }

    fn crossing_in(
        &self,
        source_space: &str,
        previous: [f32; 3],
        current: Pose,
        half_size: [f32; 2],
    ) -> Option<PortalCrossing<'_>> {
        let (source, destination) = self.endpoints(source_space)?;
        let [width, height] = half_size;
        if !source.pose.is_valid() || !valid_half_size(half_size) {
            return None;
        }
        let start = source.pose.local_position(Vec3::from_array(previous));
        let end = source.pose.local_position(current.position());
        if !start.is_finite() || !end.is_finite() || start.z < 0.0 || end.z >= 0.0 {
            return None;
        }
        let t = f64::from(start.z) / (f64::from(start.z) - f64::from(end.z));
        let point = start.as_dvec3().lerp(end.as_dvec3(), t);
        if point.x.abs() > f64::from(width) || point.y.abs() > f64::from(height) {
            return None;
        }
        let intersection =
            source
                .pose
                .space_position(Vec3::new(point.x as f32, point.y as f32, 0.0));
        Some(PortalCrossing {
            destination_space: &destination.space,
            pose: transform_pose(source.pose, destination.pose, current)?,
            intersection: intersection.to_array(),
        })
    }

    pub(crate) fn validate_half_size(&self, half_size: [f32; 2]) -> Result<(), WorldError> {
        if !valid_half_size(self.frame_half_size) {
            return Err(invalid(format!(
                "portal {} has an invalid frame half size",
                self.id
            )));
        }
        if !valid_half_size(half_size) || !self.fits_frame(half_size) {
            return Err(invalid(format!(
                "portal {} opening half size must be positive and fit within its frame",
                self.id
            )));
        }
        Ok(())
    }

    fn fits_frame(&self, half_size: [f32; 2]) -> bool {
        half_size
            .into_iter()
            .zip(self.frame_half_size)
            .all(|(extent, frame)| extent <= frame)
    }
}

fn valid_half_size(half_size: [f32; 2]) -> bool {
    half_size
        .into_iter()
        .all(|extent| extent.is_finite() && extent > 0.0)
}

fn transform_pose(source: Pose, destination: Pose, pose: Pose) -> Option<Pose> {
    if !source.is_valid() || !destination.is_valid() || !pose.is_valid() {
        return None;
    }
    let half_turn = Quat::from_xyzw(0.0, 1.0, 0.0, 0.0);
    let turn = destination.orientation() * half_turn * source.orientation().conjugate();
    let translation = destination.position() + turn * (pose.position() - source.position());
    translation.is_finite().then(|| Pose {
        translation: translation.to_array(),
        rotation: (turn * pose.orientation()).normalize().to_array(),
    })
}
