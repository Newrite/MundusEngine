//! Camera geometry for reflection from a horizontal authored water surface.
use bevy::{camera::CameraProjection, prelude::*};

/// Returns the ordinary right-handed camera and reversed-Z oblique projection
/// that retain the upper half-space. Near-surface and horizon-degenerate
/// positions have no reliable planar projection.
pub fn horizontal_mirror(
  eye: Transform,
  projection: &PerspectiveProjection,
  height: f32,
) -> Option<(Transform, PerspectiveProjection)> {
  let distance = eye.translation.y - height;
  if !distance.is_finite() || distance <= projection.near || distance >= projection.far {
    return None;
  }
  let reflect = |v: Vec3| Vec3::new(v.x, -v.y, v.z);
  let pose = Transform::from_translation(Vec3::new(
    eye.translation.x,
    height - distance,
    eye.translation.z,
  ))
  .looking_to(reflect(*eye.forward()), reflect(*eye.up()));
  let normal = pose.rotation.inverse() * Vec3::Y;
  let tan = (projection.fov * 0.5).tan();
  // The opposite far corner must lie in the retained half-space. Otherwise
  // the oblique projection would be singular or reverse the clipping side.
  if normal.x.abs() * tan * projection.aspect_ratio + normal.y.abs() * tan - normal.z <= 1e-5 {
    return None;
  }
  let mirror = PerspectiveProjection {
    near: distance,
    near_clip_plane: normal.extend(-distance),
    ..projection.clone()
  };
  mirror
    .get_clip_from_view()
    .is_finite()
    .then_some((pose, mirror))
}
