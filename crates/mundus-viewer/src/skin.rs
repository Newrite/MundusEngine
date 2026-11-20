use std::sync::Arc;

use bevy::{mesh::skinning::SkinnedMesh, prelude::*};
use mundus_world::SkinRig;

use crate::{geometry::PreparedSkin, stream::Stream, transform};

/// Optional deterministic pose time for native capture.
#[derive(Resource)]
pub(crate) struct SkinClock(pub f64);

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
    for (animation, mut transform) in &mut joints {
        let rotation = animation.rotation(seconds);
        if transform.rotation != rotation {
            transform.rotation = rotation;
        }
    }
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
        let mut rest = transform(joint.rest);
        rest.rotation = rest.rotation.normalize();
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
