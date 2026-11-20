use glam::{Mat4, Quat, Vec3};
use mundus_world::{
    MeshSkin, MeshVertex, Pose, RotationKey, RotationTrack, SkinJoint, SkinPlayback, SkinRig,
    VertexInfluences,
};

fn rig() -> SkinRig {
    let joint = |parent, translation, rotation: Quat| SkinJoint {
        parent,
        rest: Pose {
            translation,
            rotation: rotation.to_array(),
        },
    };
    SkinRig {
        joints: vec![
            joint(None, [3.0, -4.0, 1.0], Quat::from_rotation_y(0.75)),
            joint(Some(0), [0.0, 1.25, 0.0], Quat::from_rotation_z(-0.45)),
            joint(Some(1), [0.0, 0.75, 0.0], Quat::IDENTITY),
        ],
        duration: 2.0,
        tracks: vec![RotationTrack {
            joint: 1,
            keys: vec![
                RotationKey {
                    time: 0.0,
                    rotation: Quat::IDENTITY.to_array(),
                },
                RotationKey {
                    time: 1.0,
                    rotation: (-Quat::from_rotation_x(2.0)).to_array(),
                },
                RotationKey {
                    time: 2.0,
                    rotation: (-Quat::IDENTITY).to_array(),
                },
            ],
        }],
        playback: SkinPlayback::Synchronized,
    }
}

#[test]
fn inverse_rest_and_interpolated_weighted_points_stay_in_the_cooked_envelope() {
    let mut skin = MeshSkin {
        rig: rig(),
        influences: vec![VertexInfluences {
            joints: [1, 2, 0, 0],
            weights: [0.375, 0.625, 0.0, 0.0],
        }],
    };
    let inverse = skin.rig.inverse_bindposes().unwrap();
    let v = Vec3::new(3.3, -1.65, 0.4);
    let vertex = MeshVertex {
        position: v.to_array(),
        normal: [0.0, 0.0, 1.0],
        uv: [0.0; 2],
    };
    let bounds = skin.bounds(&[vertex]).unwrap();
    let track = &skin.rig.tracks[0];
    assert!(
        track
            .sample(0.5)
            .abs_diff_eq(Quat::from_rotation_x(1.0), 1e-5)
    );
    assert_eq!(skin.rig.loop_time(-0.25, 0.0), 1.75);
    assert_eq!(skin.rig.loop_time(2.0, 0.0), 0.0);
    let mut furthest = 0.0f32;
    for tick in 0..=400 {
        let time = tick as f32 / 200.0;
        let mut globals: Vec<Mat4> = Vec::new();
        for (i, joint) in skin.rig.joints.iter().enumerate() {
            let delta = if i == usize::from(track.joint) {
                track.sample(time)
            } else {
                Quat::IDENTITY
            };
            let rest = Quat::from_array(joint.rest.rotation).normalize();
            let local = Mat4::from_rotation_translation(
                rest * delta,
                Vec3::from_array(joint.rest.translation),
            );
            let parent = joint
                .parent
                .map_or(Mat4::IDENTITY, |p| globals[usize::from(p)]);
            globals.push(parent * local);
            if tick == 0 {
                assert!((globals[i] * inverse[i]).abs_diff_eq(Mat4::IDENTITY, 1e-5));
            }
        }
        let transformed = (globals[1] * inverse[1]).transform_point3(v) * 0.375
            + (globals[2] * inverse[2]).transform_point3(v) * 0.625;
        furthest = furthest.max(transformed.distance(v));
        assert!(bounds.contains(transformed.to_array()));
    }
    assert!(furthest > 0.1);
    assert_eq!(skin.rig.phase_seconds("s", "p"), 0.0);
    skin.rig.playback = SkinPlayback::Spread { seed: 23 };
    let phase = skin.rig.phase_seconds("s", "p");
    assert!((0.0..2.0).contains(&phase));
    assert_eq!(skin.rig.phase_seconds("s", "p"), phase);
    assert_ne!(skin.rig.phase_seconds("other", "p"), phase);
    assert_ne!(skin.rig.phase_seconds("s", "other"), phase);
}

#[test]
fn malformed_rigs_fail_before_sampling() {
    let cases: &[fn(&mut SkinRig)] = &[
        |r| r.joints.clear(),
        |r| r.joints[0].parent = Some(0),
        |r| r.joints[1].parent = None,
        |r| r.joints[1].parent = Some(2),
        |r| r.joints[2].rest.rotation = [0.0; 4],
        |r| r.joints[0].rest.translation[0] = f32::INFINITY,
        |r| r.duration = f32::NAN,
        |r| r.duration = 0.0,
        |r| r.tracks[0].joint = 3,
        |r| {
            r.tracks.push(RotationTrack {
                joint: 1,
                keys: vec![],
            })
        },
        |r| r.tracks[0].keys.clear(),
        |r| r.tracks[0].keys[0].time = 0.1,
        |r| r.tracks[0].keys[1].time = 0.0,
        |r| r.tracks[0].keys[1].time = f32::NAN,
        |r| r.tracks[0].keys[2].time = 3.0,
        |r| r.tracks[0].keys[2].rotation = Quat::from_rotation_y(0.125).to_array(),
        |r| r.tracks[0].keys[1].rotation = [0.0; 4],
    ];
    for (i, change) in cases.iter().enumerate() {
        let mut rig = rig();
        change(&mut rig);
        assert!(rig.inverse_bindposes().is_err(), "case {i}");
    }
}

#[test]
fn invalid_weights_or_unrepresentable_envelope_are_rejected() {
    let mut skin = MeshSkin {
        rig: rig(),
        influences: vec![VertexInfluences {
            joints: [0; 4],
            weights: [1.0, 0.0, 0.0, 0.0],
        }],
    };
    let vertices = [MeshVertex::default()];
    for weights in [[0.0; 4], [-0.25, 1.25, 0.0, 0.0], [f32::NAN, 0.0, 0.0, 0.0]] {
        skin.influences[0].weights = weights;
        assert!(skin.bounds(&vertices).is_err());
    }
    skin.influences[0].weights = [1.0, 0.0, 0.0, 0.0];
    assert!(skin.bounds(&[]).is_err());
    skin.influences[0].joints[3] = 3;
    assert!(skin.bounds(&vertices).is_err());
    skin.influences[0].joints[3] = 0;
    let vertices = [MeshVertex {
        position: [f32::MAX; 3],
        ..MeshVertex::default()
    }];
    assert!(skin.bounds(&vertices).is_err());
}
