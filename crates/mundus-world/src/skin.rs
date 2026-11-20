use glam::{DVec3, Mat4, Quat, Vec3};
use serde::{Deserialize, Serialize};

use crate::{Bounds, MeshVertex, Pose, WorldError, invalid};

/// A skinned mesh carries one loop and one palette shared by its placements.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkinLayout {
    pub joint_count: u32,
    pub rig_bytes: u64,
    pub palette_translation_bound: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VertexInfluences {
    pub joints: [u16; 4],
    pub weights: [f32; 4],
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshSkin {
    pub influences: Vec<VertexInfluences>,
    pub rig: SkinRig,
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkinRig {
    pub joints: Vec<SkinJoint>,
    pub duration: f32,
    pub tracks: Vec<RotationTrack>,
    #[serde(default)]
    pub playback: SkinPlayback,
}

/// Validated rig whose rest rotations and track keys were normalized once for playback.
pub struct PreparedSkinRig(SkinRig);

impl PreparedSkinRig {
    pub fn joints(&self) -> &[SkinJoint] {
        &self.0.joints
    }

    /// Joint indices in the same order as the animation tracks.
    pub fn tracked_joints(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.tracks.iter().map(|track| usize::from(track.joint))
    }

    pub fn phase_seconds(&self, space: &str, placement: &str) -> f64 {
        self.0.phase_seconds(space, placement)
    }

    /// Sample the rest-local pose of a track at the placement's clock and phase.
    pub fn local_rotation(&self, track: usize, seconds: f64, phase: f64) -> Quat {
        let track = &self.0.tracks[track];
        let time = self.0.loop_time(seconds, phase);
        let rest = Quat::from_array(self.0.joints[usize::from(track.joint)].rest.rotation);
        (rest * track.sample_with(time, Quat::from_array)).normalize()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkinJoint {
    pub parent: Option<u16>,
    pub rest: Pose,
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RotationTrack {
    pub joint: u16,
    pub keys: Vec<RotationKey>,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RotationKey {
    pub time: f32,
    pub rotation: [f32; 4],
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum SkinPlayback {
    #[default]
    Synchronized,
    Spread {
        seed: u64,
    },
}

struct BindPose {
    inverse: Vec<Mat4>,
    chains: Vec<(f64, u32)>,
    palette_translation_bound: f64,
}

pub(crate) fn skin_roundoff(depth: u32, magnitude: f64) -> f64 {
    64.0 * f64::from(depth) * (f64::from(f32::EPSILON) * magnitude + f64::from(f32::MIN_POSITIVE))
}

impl SkinRig {
    /// Compute inverse bind matrices from authored poses, then reuse the rig storage for playback.
    pub fn prepare(mut self) -> Result<(PreparedSkinRig, Vec<Mat4>), WorldError> {
        let inverse = self.inverse_bindposes()?;
        for joint in &mut self.joints {
            joint.rest.rotation = Quat::from_array(joint.rest.rotation).normalize().to_array();
        }
        for track in &mut self.tracks {
            for key in &mut track.keys {
                key.rotation = Quat::from_array(key.rotation).normalize().to_array();
            }
        }
        Ok((PreparedSkinRig(self), inverse))
    }

    /// Validate a parent-before-child tree and its authored loop before use.
    /// Matrices map bind-space mesh points into individual joint spaces.
    pub fn inverse_bindposes(&self) -> Result<Vec<Mat4>, WorldError> {
        Ok(self.bind_pose()?.inverse)
    }

    fn bind_pose(&self) -> Result<BindPose, WorldError> {
        if self.joints.is_empty() || self.joints.len() > usize::from(u16::MAX) + 1 {
            return Err(invalid("skin joint count outside the u16 palette"));
        }
        if !(self.duration.is_finite() && self.duration > 0.0) {
            return Err(invalid("skin loop duration must be finite and positive"));
        }
        let mut tracked = vec![false; self.joints.len()];
        for track in &self.tracks {
            let Some(seen) = tracked.get_mut(usize::from(track.joint)) else {
                return Err(invalid("skin rotation track joint outside palette"));
            };
            if std::mem::replace(seen, true) {
                return Err(invalid("duplicate skin rotation track"));
            }
            track.validate(self.duration)?;
        }

        let mut matrices: Vec<Mat4> = Vec::with_capacity(self.joints.len());
        for (i, joint) in self.joints.iter().enumerate() {
            if !joint.rest.is_valid() {
                return Err(invalid("invalid skin joint rest pose"));
            }
            let local =
                Mat4::from_rotation_translation(joint.rest.orientation(), joint.rest.position());
            let matrix = match (i, joint.parent) {
                (0, None) => local,
                (_, Some(parent)) if usize::from(parent) < i => {
                    matrices[usize::from(parent)] * local
                }
                _ => {
                    return Err(invalid(
                        "skin joints require one root and preceding parents",
                    ));
                }
            };
            if !matrix.is_finite() {
                return Err(invalid("non-finite global rest pose"));
            }
            matrices.push(matrix);
        }
        let root_length = self.joints[0].rest.position().as_dvec3().length();
        let mut chains: Vec<(f64, u32)> = Vec::with_capacity(matrices.len());
        let mut palette_translation_bound = 0.0_f64;
        for (matrix, joint) in matrices.iter_mut().zip(&self.joints) {
            let determinant = matrix.determinant();
            if !determinant.is_finite() || determinant <= 0.0 {
                return Err(invalid("unrepresentable joint inverse bind"));
            }
            *matrix = matrix.inverse();
            if !matrix.is_finite() {
                return Err(invalid("non-finite joint inverse bind"));
            }
            let (length, depth) = joint.parent.map_or((0.0, 1), |parent| {
                let (length, depth) = chains[usize::from(parent)];
                (
                    length + joint.rest.position().as_dvec3().length(),
                    depth + 1,
                )
            });
            chains.push((length, depth));
            // Bone rotations preserve lengths. Bound the global joint translation and
            // the rotated translation of its inverse bind before they can cancel.
            // The shader reads all four matrices, even in a zero-weight lane.
            let magnitude = root_length + length + matrix.w_axis.truncate().as_dvec3().length();
            let bound = magnitude + skin_roundoff(depth, magnitude);
            if bound > f64::from(f32::MAX) {
                return Err(invalid("unrepresentable animated palette translation"));
            }
            palette_translation_bound = palette_translation_bound.max(bound);
        }
        Ok(BindPose {
            inverse: matrices,
            chains,
            palette_translation_bound,
        })
    }

    pub fn phase_seconds(&self, space: &str, placement: &str) -> f64 {
        let SkinPlayback::Spread { seed } = self.playback else {
            return 0.0;
        };
        let mut hash = blake3::Hasher::new();
        hash.update(b"mundus:skin-phase\0");
        hash.update(&seed.to_le_bytes());
        hash.update(space.as_bytes());
        hash.update(&[0]);
        hash.update(placement.as_bytes());
        let bytes = *hash.finalize().as_bytes();
        let bits = u64::from_le_bytes(bytes[..8].try_into().unwrap()) >> 11;
        f64::from(self.duration) * (bits as f64 / (1u64 << 53) as f64)
    }

    /// Wrap finite clock seconds before adding the phase to retain phase at large times.
    pub fn loop_time(&self, seconds: f64, phase: f64) -> f32 {
        let duration = f64::from(self.duration);
        (seconds.rem_euclid(duration) + phase.rem_euclid(duration)).rem_euclid(duration) as f32
    }
}

impl RotationTrack {
    fn validate(&self, duration: f32) -> Result<(), WorldError> {
        if self.keys.len() < 2
            || self.keys[0].time != 0.0
            || self.keys.last().unwrap().time != duration
            || self.keys.windows(2).any(|k| k[1].time <= k[0].time)
        {
            return Err(invalid(
                "skin keys must strictly span zero to loop duration",
            ));
        }
        for key in &self.keys {
            let q = Quat::from_array(key.rotation);
            if !key.time.is_finite() || !q.is_finite() || (q.length_squared() - 1.0).abs() > 1e-4 {
                return Err(invalid("invalid skin rotation key"));
            }
        }
        let first = Quat::from_array(self.keys[0].rotation).normalize();
        let last = Quat::from_array(self.keys.last().unwrap().rotation).normalize();
        if first != last && first != -last {
            return Err(invalid(
                "skin rotation loop endpoints must agree up to sign",
            ));
        }
        Ok(())
    }

    /// Shortest-arc rest-local rotation delta for a validated track and wrapped time.
    pub fn sample(&self, time: f32) -> Quat {
        self.sample_with(time, |key| Quat::from_array(key).normalize())
    }

    fn sample_with(&self, time: f32, rotation: impl Fn([f32; 4]) -> Quat) -> Quat {
        let right = self
            .keys
            .partition_point(|key| key.time < time)
            .clamp(1, self.keys.len() - 1);
        let [a, b] = [self.keys[right - 1], self.keys[right]];
        let fraction = ((time - a.time) / (b.time - a.time)).clamp(0.0, 1.0);
        rotation(a.rotation)
            .slerp(rotation(b.rotation), fraction)
            .normalize()
    }
}

impl MeshSkin {
    /// The local radius includes every parent link and the point's distance from
    /// its influence joint. Rotations preserve lengths; normalized nonnegative
    /// skin weights make each final point a convex combination of bounded points.
    pub fn bounds(&self, vertices: &[MeshVertex]) -> Result<Bounds, WorldError> {
        Ok(self.measure_bounds(vertices)?.0)
    }

    /// Derive the animated vertex envelope and an outward-rounded palette bound for the descriptor.
    pub fn bounds_and_palette(&self, vertices: &[MeshVertex]) -> Result<(Bounds, f64), WorldError> {
        let (bounds, required) = self.measure_bounds(vertices)?;
        // Leave room for the decimal JSON round trip before checking it against
        // the independently recomputed f64 requirement on decode.
        Ok((bounds, f64::from((required as f32).next_up().min(f32::MAX))))
    }

    pub(crate) fn measure_bounds(
        &self,
        vertices: &[MeshVertex],
    ) -> Result<(Bounds, f64), WorldError> {
        if vertices.len() != self.influences.len() || vertices.is_empty() {
            return Err(invalid("skin needs one influence tuple per vertex"));
        }
        let bind = self.rig.bind_pose()?;
        let root = self.rig.joints[0].rest.position().as_dvec3();
        let mut radius = 0.0f64;
        for (vertex, influence) in vertices.iter().zip(&self.influences) {
            let sum: f64 = influence.weights.into_iter().map(f64::from).sum();
            if !influence.weights.iter().all(|w| (0.0..=1.0).contains(w))
                || (sum - 1.0).abs() > f64::from(f32::EPSILON) * 2.0
            {
                return Err(invalid("invalid normalized skin weights"));
            }
            let position = Vec3::from_array(vertex.position).as_dvec3();
            if !position.is_finite() {
                return Err(invalid("non-finite skin vertex position"));
            }
            for (&joint, weight) in influence.joints.iter().zip(influence.weights) {
                let j = usize::from(joint);
                let matrix = bind
                    .inverse
                    .get(j)
                    .ok_or_else(|| invalid("skin influence joint outside palette"))?;
                if weight == 0.0 {
                    continue;
                }
                let (length, depth) = bind.chains[j];
                let distance = length + matrix.as_dmat4().transform_point3(position).length();
                // Allow for float matrix products, hierarchy propagation, weight
                // rounding and cancellation when moving away from a large rest origin.
                let scale = root.abs().max_element() + position.abs().max_element() + distance;
                let pad = skin_roundoff(depth, scale);
                radius = radius.max(distance + pad);
            }
        }
        let extent = DVec3::splat(radius);
        let min = (root - extent).as_vec3().to_array().map(f32::next_down);
        let max = (root + extent).as_vec3().to_array().map(f32::next_up);
        if !min.into_iter().chain(max).all(f32::is_finite) {
            return Err(invalid("unrepresentable animated mesh bounds"));
        }
        Ok((Bounds { min, max }, bind.palette_translation_bound))
    }
}
