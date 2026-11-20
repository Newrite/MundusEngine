use std::sync::Arc;

use bevy::{camera::primitives::Aabb, mesh::skinning::SkinnedMesh, prelude::*};
use mundus_world::{Bounds, Pose, SkinRig};

use crate::{geometry::PreparedSkin, stream::Stream, transform};

/// Optional deterministic pose time for native capture.
#[derive(Resource)]
pub(crate) struct SkinClock(pub f64);

pub(super) fn placed_transform(pose: Pose) -> Transform {
    let mut transform = transform(pose);
    transform.rotation = transform.rotation.normalize();
    transform
}

/// Preserve both finite local endpoints when converting to Bevy's center/half extents.
pub(super) fn aabb(bounds: Bounds) -> Aabb {
    let min = Vec3::from_array(bounds.min).as_dvec3();
    let max = Vec3::from_array(bounds.max).as_dvec3();
    let center = min.midpoint(max).as_vec3();
    let half = (max - center.as_dvec3()).max(center.as_dvec3() - min);
    let half = half.to_array().map(|wide| {
        let nearest = wide as f32;
        if f64::from(nearest) < wide {
            nearest.next_up()
        } else {
            nearest
        }
    });
    Aabb {
        center: center.into(),
        half_extents: Vec3::from_array(half).into(),
    }
}

#[derive(Component)]
pub(crate) struct AnimatedJoint {
    rig: Arc<SkinRig>,
    track: usize,
    phase: f64,
}

impl AnimatedJoint {
    fn rotation(&self, seconds: f64) -> Quat {
        let track = &self.rig.tracks[self.track];
        let rest = self.rig.joints[usize::from(track.joint)].rest.rotation;
        let time = self.rig.loop_time(seconds, self.phase);
        (Quat::from_array(rest).normalize() * track.sample(time)).normalize()
    }
}

pub(super) fn animate(
    time: Res<Time<Real>>,
    fixed: Option<Res<SkinClock>>,
    mut stream: ResMut<Stream>,
    mut joints: Query<(&AnimatedJoint, &mut Transform)>,
) {
    if !stream.has_skinned_rooms() {
        return;
    }
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.skin_poses").entered();
    let seconds = fixed
        .as_deref()
        .map_or_else(|| time.elapsed_secs_f64(), |clock| clock.0);
    stream.skin_seconds = seconds;
    joints
        .par_iter_mut()
        .for_each(|(animation, mut transform)| {
            let rotation = animation.rotation(seconds);
            if transform.rotation != rotation {
                transform.rotation = rotation;
            }
        });
}

/// Publish a complete placed hierarchy and its weighted draw in one command flush.
pub(super) fn install(
    commands: &mut Commands,
    draw: Entity,
    mesh: &Handle<Mesh>,
    prepared: &PreparedSkin,
    phase: f64,
    seconds: f64,
) {
    let mut joints = Vec::with_capacity(prepared.rig.joints.len());
    for joint in &prepared.rig.joints {
        let parent = joint.parent.map_or(draw, |i| joints[usize::from(i)]);
        let rest = placed_transform(joint.rest);
        joints.push(commands.spawn((rest, ChildOf(parent))).id());
    }
    for (index, track) in prepared.rig.tracks.iter().enumerate() {
        let animation = AnimatedJoint {
            rig: prepared.rig.clone(),
            track: index,
            phase,
        };
        let joint = usize::from(track.joint);
        let mut posed = transform(prepared.rig.joints[joint].rest);
        posed.rotation = animation.rotation(seconds);
        commands.entity(joints[joint]).insert((posed, animation));
    }
    commands.entity(draw).insert((
        Mesh3d(mesh.clone()),
        SkinnedMesh {
            inverse_bindposes: prepared.inverse_bindposes.clone(),
            joints,
        },
    ));
}

/// Two logical Mat4 palettes. Bevy allocates in units of four joints.
pub(super) fn pose_bytes(joints: u32) -> u64 {
    u64::from(joints).next_multiple_of(4) * size_of::<Mat4>() as u64 * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_aabb_encloses_wide_ranges_and_rounded_midpoints() {
        let start = 16_777_216.0_f32;
        let spans = Bounds {
            min: [-f32::MAX, start, -0.9],
            max: [f32::MAX, start.next_up(), 0.2],
        };
        let aabb = aabb(spans);
        for i in 0..3 {
            let center = f64::from(aabb.center[i]);
            let half = f64::from(aabb.half_extents[i]);
            assert!(center.is_finite() && half.is_finite());
            assert!(center - half <= f64::from(spans.min[i]));
            assert!(center + half >= f64::from(spans.max[i]));
        }
    }
}
