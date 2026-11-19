use super::*;
use crate::portal::Candidate;
use bevy::prelude::*;
use mundus_world::{Portal, PortalEndpoint, Pose, Primitive};

fn subject(id: usize, pose: Transform, size: Vec3) -> PlacementSubject {
    PlacementSubject {
        bounds: SubjectBounds::new(
            pose,
            Primitive::Box {
                size: size.to_array(),
            },
        ),
        texture: Some(id),
        mesh: id.is_multiple_of(2).then_some(id),
    }
}

fn assert_brute_force(
    subjects: &[PlacementSubject],
    index: &PlacementIndex,
    view: &TextureView,
) -> Vec<(usize, u32)> {
    let expected: Vec<_> = subjects
        .iter()
        .enumerate()
        .filter_map(|(id, s)| view.pixels(&s.bounds).map(|pixels| (id, pixels)))
        .collect();
    let mut actual = Vec::new();
    index.for_each_projected(view, |s, pixels| actual.push((s.texture.unwrap(), pixels)));
    actual.sort_unstable();
    assert_eq!(actual, expected);
    actual
}

fn portal_view(visible: bool) -> TextureView {
    let endpoint = |space: &str, translation| PortalEndpoint {
        space: space.into(),
        pose: Pose {
            translation,
            ..Pose::IDENTITY
        },
    };
    let portal = Portal {
        id: "gate".into(),
        a: endpoint("source", [0.75, 0.0, -3.0]),
        b: endpoint("target", [0.0, 0.0, -8.0]),
        frame_half_size: [1.5, 0.9],
        half_size: [1.0, 0.8],
    };
    TextureView::main(Transform::IDENTITY, UVec2::new(960, 600))
        .portal(
            &Candidate {
                portal: &portal,
                source: &portal.a,
                target: &portal.b,
                visible,
                demand: true,
            },
            Transform::IDENTITY,
        )
        .unwrap()
}

#[test]
fn projected_ids_and_pixels_match_a_full_scan_for_main_portal_and_prefetch() {
    let main = TextureView::main(Transform::IDENTITY, UVec2::new(960, 600));
    let views = [
        main.clone(),
        portal_view(true),
        portal_view(false),
        TextureView::main(
            Transform::from_xyz(16.0, 7.0, -9.0).with_rotation(Quat::from_euler(
                EulerRot::YXZ,
                1.2,
                -0.65,
                0.3,
            )),
            UVec2::new(301, 900),
        ),
    ];
    let dataset = || {
        let mut subjects = vec![
            subject(0, Transform::from_xyz(0.0, 0.0, -0.08), Vec3::splat(0.1)), // intersects near
            subject(1, Transform::from_xyz(0.0, 0.0, -12.0), Vec3::ONE), // behind destination plane
            subject(2, Transform::from_xyz(-2.0, 0.0, -4.0), Vec3::splat(0.1)), // outside aperture
            subject(3, Transform::from_xyz(1.0, 0.0, -7.99), Vec3::ONE), // crosses entrance
            subject(4, Transform::from_xyz(0.0, 0.0, 1.0), Vec3::splat(0.1)), // behind camera
        ];
        for i in 1..=4096 {
            let x = ((i * 93) % 191) as f32 - 95.0;
            let y = ((i * 97) % 53) as f32 - 26.0;
            let z = ((i * 137) % 257) as f32 - 170.0;
            let pose = Transform::from_xyz(x, y, z).with_rotation(Quat::from_euler(
                EulerRot::YXZ,
                x * 0.05,
                y * 0.1,
                z * 0.01,
            ));
            let size = if i % 19 == 0 {
                Vec3::new(0.2, 0.1, 42.0)
            } else {
                Vec3::splat(0.5)
            };
            subjects.push(subject(subjects.len(), pose, size));
        }
        subjects
    };
    let original = dataset();
    let index = PlacementIndex::new(dataset());
    for (id, s) in original.iter().enumerate() {
        assert_eq!(index.subject(id).mesh, s.mesh);
        assert_eq!(index.subject(id).texture, Some(id));
    }
    for view in &views {
        assert_brute_force(&original, &index, view);
    }
    let visible = |view: &TextureView, id| view.pixels(&index.subject(id).bounds).is_some();
    assert!(visible(&views[0], 0) && visible(&views[0], 1) && visible(&views[0], 2));
    assert!(!visible(&views[1], 1) && !visible(&views[1], 2) && visible(&views[1], 3));
    assert!(!visible(&views[0], 4) && visible(&views[2], 4));
}

#[test]
fn distant_offscreen_clusters_skip_exact_subject_tests() {
    let view = TextureView::main(Transform::IDENTITY, UVec2::new(640, 480));
    let index = PlacementIndex::new(
        (0..50_000)
            .map(|i| {
                let x = if i == 0 { 0.0 } else { 50_000.0 + i as f32 };
                subject(i, Transform::from_xyz(x, 0.0, -50.0), Vec3::ONE)
            })
            .collect(),
    );
    let mut candidates = 0;
    index.for_each_candidate(&view, |_| candidates += 1);
    assert!((1..=16).contains(&candidates), "{candidates} candidates");
    let mut accepted = Vec::new();
    index.for_each_projected(&view, |s, pixels| accepted.push((s.texture, pixels)));
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].0, Some(0));
    assert!(accepted[0].1 > 0);
}

#[test]
fn extreme_bounds_and_rounding_at_the_camera_and_crop_fall_back_conservatively() {
    let make = || {
        (0..256)
            .map(|i| {
                let x = if i == 255 {
                    f32::INFINITY
                } else {
                    (i as f32 - 64.0) * 64.0
                };
                let shift = Vec3::new(1e9, -2e8, 1e8);
                let mut p = shift + Vec3::new(x, (i % 17) as f32 * 16.0, -x);
                if i % 11 == 0 {
                    p = Vec3::new(i as f32 * 1e32, 0.0, -1e34);
                }
                subject(
                    i,
                    Transform::from_translation(p).with_rotation(Quat::from_rotation_y(0.3)),
                    Vec3::new(8192.0, 512.0, 1.0),
                )
            })
            .collect::<Vec<_>>()
    };
    let original = make();
    let index = PlacementIndex::new(make());
    for camera in [
        Transform::IDENTITY,
        Transform::from_xyz(1e9, -2e8, 1e8).with_rotation(Quat::from_rotation_y(0.2)),
    ] {
        let view = TextureView::main(camera, UVec2::new(400, 1100));
        assert_brute_force(&original, &index, &view);
    }
    let mut visited = false;
    PlacementIndex::new(vec![]).for_each_projected(&portal_view(false), |_, _| visited = true);
    assert!(!visited);
}
