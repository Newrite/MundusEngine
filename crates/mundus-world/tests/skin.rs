use glam::{Mat4, Quat, Vec3};
use mundus_world::{
    Bounds, MeshAsset, MeshLod, MeshSkin, MeshVertex, Pose, RotationKey, RotationTrack, SkinJoint,
    SkinLayout, SkinPlayback, SkinRig, VertexInfluences,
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
fn prepared_rotations_match_raw_bits_at_keys_and_wrapped_clocks() {
    let authored = || {
        let mut raw = rig();
        raw.playback = SkinPlayback::Spread { seed: 23 };
        for joint in &mut raw.joints {
            joint.rest.rotation = joint.rest.rotation.map(|v| v * 1.00002);
        }
        for key in &mut raw.tracks[0].keys {
            key.rotation = key.rotation.map(|v| v * 0.99998);
        }
        raw
    };
    let raw = authored();
    let (prepared, inverse) = authored().prepare().unwrap();
    let bits = |q: Quat| q.to_array().map(f32::to_bits);
    let phase = raw.phase_seconds("room", "actor");
    assert_eq!(
        prepared.phase_seconds("room", "actor").to_bits(),
        phase.to_bits()
    );
    assert!(prepared.tracked_joints().eq([1]));
    let raw_inverse = raw.inverse_bindposes().unwrap();
    assert_eq!(prepared.joints().len(), raw.joints.len());
    for (i, joint) in prepared.joints().iter().enumerate() {
        let expected = Quat::from_array(raw.joints[i].rest.rotation).normalize();
        assert_eq!(joint.rest.rotation.map(f32::to_bits), bits(expected));
        assert_eq!(
            inverse[i].to_cols_array().map(f32::to_bits),
            raw_inverse[i].to_cols_array().map(f32::to_bits)
        );
    }
    let clocks = [
        -1e300,
        -1e-300,
        -0.0,
        f64::from(1.0_f32.next_down()),
        1.0,
        f64::from(1.0_f32.next_up()),
        2.0_f64.next_down(),
        2.0,
        1e300,
    ];
    let rest = Quat::from_array(raw.joints[1].rest.rotation).normalize();
    for offset in [0.0, phase] {
        for seconds in clocks {
            let time = raw.loop_time(seconds, offset);
            let expected = (rest * raw.tracks[0].sample(time)).normalize();
            assert_eq!(
                bits(prepared.local_rotation(0, seconds, offset)),
                bits(expected)
            );
        }
    }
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
    for weights in [
        [0.0; 4],
        [-0.25, 1.25, 0.0, 0.0],
        [f32::NAN, 0.0, 0.0, 0.0],
        [1.0_f32.next_up(), 0.0, 0.0, 0.0],
    ] {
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

#[test]
fn a_zero_weight_joint_cannot_overflow_its_animated_palette() {
    let mut rig = rig();
    for (joint, x) in rig.joints.iter_mut().zip([0.0, 2e38, -2e38]) {
        joint.rest = Pose {
            translation: [x, 0.0, 0.0],
            ..Pose::IDENTITY
        };
    }
    rig.tracks[0].keys[1].rotation = [0.0, 0.0, 1.0, 0.0];
    let skin = MeshSkin {
        rig,
        influences: vec![VertexInfluences {
            joints: [0, 2, 0, 0],
            weights: [1.0, 0.0, 0.0, 0.0],
        }],
    };
    let error = skin.bounds(&[MeshVertex::default()]).unwrap_err();
    assert!(error.to_string().contains("palette translation"), "{error}");
}

#[test]
fn placed_bounds_enclose_world_space_weight_blending_and_preserve_rigid_bounds() {
    let weights = [0.3_f32, 0.7, 0.0, 0.0];
    assert_eq!(weights.into_iter().map(f64::from).sum::<f64>(), 1.0);
    let skin = MeshSkin {
        rig: SkinRig {
            joints: vec![SkinJoint {
                parent: None,
                rest: Pose::IDENTITY,
            }],
            duration: 1.0,
            tracks: vec![],
            playback: SkinPlayback::Synchronized,
        },
        influences: vec![
            VertexInfluences {
                joints: [0; 4],
                weights
            };
            3
        ],
    };
    let vertices =
        [[0.0, 0.0, 0.0], [0.0, 1e-5, 0.0], [0.0, 0.0, 1e-5]].map(|position| MeshVertex {
            position,
            ..MeshVertex::default()
        });
    let (bounds, palette_translation_bound) = skin.bounds_and_palette(&vertices).unwrap();
    let mut mesh = MeshAsset {
        tangents: false,
        id: "tiny".into(),
        key: "tiny.mesh".into(),
        bounds,
        lods: vec![MeshLod {
            vertices: 3,
            indices: 3,
            error: 0.0,
        }],
        skin: Some(SkinLayout {
            joint_count: 1,
            rig_bytes: 1,
            palette_translation_bound,
        }),
    };
    let x = 1500.0_f32.next_up();
    let pose = Pose {
        translation: [x, 0.0, 0.0],
        ..Pose::IDENTITY
    };
    let blended = x * weights[0] + x * weights[1];
    assert!(blended > x + mesh.bounds.max[0]);
    let placed = mesh.local_bounds_at(pose).unwrap();
    assert!(blended <= x + placed.max[0]);
    let space = Bounds {
        min: [0.0, -1.0, -1.0],
        max: [x, 1.0, 1.0],
    };
    assert!(!mesh.fits(space, pose).unwrap());
    mesh.skin.as_mut().unwrap().palette_translation_bound = 2e38;
    assert!(
        mesh.local_bounds_at(Pose {
            translation: [2e38, 0.0, 0.0],
            ..pose
        })
        .is_err()
    );
    mesh.skin = None;
    assert_eq!(mesh.local_bounds_at(pose).unwrap(), mesh.bounds);
    assert!(mesh.fits(space, pose).unwrap());
}
