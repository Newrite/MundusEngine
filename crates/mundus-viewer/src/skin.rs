use std::{collections::VecDeque, sync::Arc, time::Instant};

use bevy::{camera::primitives::Aabb, mesh::skinning::SkinnedMesh, prelude::*};
use mundus_world::{Bounds, PlacementPageId, Pose, PreparedSkinRig};

use crate::{frame_budget::FrameBudget, geometry::PreparedSkin, stream::Stream, transform};

/// One cursor per admitted placement owner and mesh group, rotated after each whole rig.
#[derive(Default)]
pub(super) struct InstallQueue {
    groups: VecDeque<(Arc<str>, Option<PlacementPageId>, usize)>,
}

pub(super) enum InstallStep {
    WaitingForMesh,
    More,
    Finished,
}

impl InstallQueue {
    pub(super) fn admit(
        &mut self,
        space: &Arc<str>,
        page: Option<PlacementPageId>,
        slots: impl Iterator<Item = usize>,
    ) {
        self.groups
            .extend(slots.map(|slot| (space.clone(), page, slot)));
    }

    pub(super) fn release(&mut self, space: &str) {
        self.groups.retain(|(name, _, _)| name.as_ref() != space);
    }

    pub(super) fn release_direct(&mut self, space: &str) {
        self.groups
            .retain(|(name, owner, _)| name.as_ref() != space || owner.is_some());
    }

    pub(super) fn release_page(&mut self, space: &str, page: PlacementPageId) {
        self.groups
            .retain(|(name, owner, _)| name.as_ref() != space || *owner != Some(page));
    }

    pub(super) fn run(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        mut install: impl FnMut(&str, Option<PlacementPageId>, usize) -> InstallStep,
    ) {
        let mut waiting = VecDeque::new();
        while let Some((space, page, slot)) = self.groups.front() {
            let Some(step) = budget.run(|| Some(install(space, *page, *slot))) else {
                break;
            };
            let group = self.groups.pop_front().expect("group just visited");
            match step {
                InstallStep::Finished => {}
                InstallStep::More => self.groups.push_back(group),
                // Recheck on the next update, behind groups that have waited for a turn.
                InstallStep::WaitingForMesh => waiting.push_back(group),
            }
        }
        self.groups.append(&mut waiting);
    }
}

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
    rig: Arc<PreparedSkinRig>,
    track: usize,
    phase: f64,
}

impl AnimatedJoint {
    fn rotation(&self, seconds: f64) -> Quat {
        self.rig.local_rotation(self.track, seconds, self.phase)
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
    let mut joints = Vec::with_capacity(prepared.rig.joints().len());
    for joint in prepared.rig.joints() {
        let parent = joint.parent.map_or(draw, |i| joints[usize::from(i)]);
        let rest = transform(joint.rest);
        joints.push(commands.spawn((rest, ChildOf(parent))).id());
    }
    for (index, joint) in prepared.rig.tracked_joints().enumerate() {
        let animation = AnimatedJoint {
            rig: prepared.rig.clone(),
            track: index,
            phase,
        };
        let mut posed = transform(prepared.rig.joints()[joint].rest);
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
    fn timed_install_rotates_whole_rigs_across_spaces_and_new_arrivals() {
        use std::{cell::Cell, time::Duration};

        let mut queue = InstallQueue::default();
        queue.admit(&Arc::from("hall"), None, [0, 1].into_iter());
        queue.admit(&Arc::from("dock"), None, [2].into_iter());
        let mut remaining = [1, 3, 2, 1];
        let elapsed = Cell::new(Duration::ZERO);
        let start = Instant::now();
        for (frame, expected) in [
            vec![("hall", 1), ("dock", 2)],
            vec![("hall", 1), ("dock", 2)],
            vec![("hall", 0), ("annex", 3), ("hall", 1)],
        ]
        .into_iter()
        .enumerate()
        {
            if frame == 1 {
                queue.admit(&Arc::from("annex"), None, [3].into_iter());
            }
            let mut budget =
                FrameBudget::new(Duration::from_micros(1_000), || start + elapsed.get());
            let mut installs = Vec::new();
            queue.run(&mut budget, |space, _, slot| {
                if slot == 0 && frame == 0 {
                    elapsed.set(elapsed.get() + Duration::from_micros(100));
                    return InstallStep::WaitingForMesh;
                }
                elapsed.set(elapsed.get() + Duration::from_micros([300, 400, 1_500, 150][slot]));
                installs.push((space.to_string(), slot));
                remaining[slot] -= 1;
                if remaining[slot] == 0 {
                    InstallStep::Finished
                } else {
                    InstallStep::More
                }
            });
            assert_eq!(
                installs
                    .iter()
                    .map(|(space, slot)| (space.as_str(), *slot))
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(budget.spent.as_micros(), [2_000, 1_900, 850][frame]);
        }
        assert_eq!(remaining, [0; 4]);
        assert!(queue.groups.is_empty());
    }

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
