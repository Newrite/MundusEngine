use super::*;
use crate::portal::Candidate;
use crate::texture::TextureView;
use bevy::prelude::*;
use mundus_world::{Portal, PortalEndpoint, Pose, Primitive};

#[test]
fn original_ordinals_include_subjects_without_demand_slots() {
    for count in [0, 3, 48] {
        let subjects = (0..count)
            .map(|ordinal| {
                let mut s = subject(
                    ordinal,
                    Transform::from_xyz(ordinal as f32, 0.0, -10.0),
                    Vec3::ONE,
                );
                s.textures =
                    MaterialTextures::only_base_color((count > 3 && ordinal % 3 == 0).then_some(0));
                s.mesh = (count > 3 && ordinal % 5 == 0).then_some(1);
                s
            })
            .collect();
        let index = PlacementIndex::new(subjects);
        for ordinal in 0..count {
            let s = index.subject(ordinal);
            assert_eq!(s.bounds.center.x, ordinal as f32);
            assert_eq!(
                s.textures.base_color(),
                (count > 3 && ordinal % 3 == 0).then_some(0)
            );
            assert_eq!(s.mesh, (count > 3 && ordinal % 5 == 0).then_some(1));
        }
        if count <= 3 {
            assert!(index.groups.is_empty());
        }
    }
}

fn subject(id: usize, pose: Transform, size: Vec3) -> PlacementSubject {
    PlacementSubject {
        bounds: SubjectBounds::new(
            pose,
            Primitive::Box {
                size: size.to_array(),
            },
        ),
        textures: MaterialTextures::only_base_color(Some(id)),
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
    let volume = view.culling_volume();
    for group in &index.groups {
        let pixels = index.maximum(group, volume.as_ref(), 0, |s| view.pixels(s));
        if pixels > 0 {
            actual.push((group.textures.base_color().unwrap(), pixels));
        }
    }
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
fn depth_extent_does_not_inflate_a_narrow_subjects_screen_width() {
    let view = TextureView::main(Transform::IDENTITY, UVec2::new(960, 600));
    let index = PlacementIndex::new(
        [-8., 8.]
            .into_iter()
            .flat_map(|x| {
                [-8., 8.].map(|y| {
                    subject(
                        0,
                        Transform::from_xyz(x, y, -100.),
                        Vec3::new(0.1, 0.1, 20.),
                    )
                })
            })
            .collect(),
    );
    let volume = view.culling_volume().unwrap();
    let node = &index.nodes[0];
    let (_, upper) = volume.pixel_bound(node.bounds, node.max_diameter, node.max_widths);
    let exact = index
        .subjects
        .iter()
        .filter_map(|s| view.pixels(&s.bounds))
        .max()
        .unwrap();
    assert!(
        exact > 0 && upper >= exact && upper < 24,
        "exact {exact} upper {upper}"
    );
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
        assert_eq!(index.subject(id).textures.base_color(), Some(id));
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
                let mut s = subject(i, Transform::from_xyz(x, 0.0, -50.0), Vec3::ONE);
                s.textures = MaterialTextures::only_base_color(Some(0));
                s.mesh = None;
                s
            })
            .collect(),
    );
    let mut candidates = 0;
    let volume = view.culling_volume();
    let maximum = index.maximum(&index.groups[0], volume.as_ref(), 0, |s| {
        candidates += 1;
        view.pixels(s)
    });
    assert!((1..=16).contains(&candidates), "{candidates} candidates");
    assert_eq!(Some(maximum), view.pixels(&index.subject(0).bounds));
    assert!(maximum > 0);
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
    assert!(PlacementIndex::new(vec![]).groups.is_empty());
}

#[test]
fn many_visible_placements_with_shared_assets_skip_exact_projections() {
    let view = TextureView::main(Transform::from_xyz(0.0, 56.0, 0.0), UVec2::new(960, 600));
    let subjects = (0..100_000)
        .map(|i| {
            let depth = 200.0 + 8.0 * (i / 400) as f32;
            let x = (i % 400) as f32 / 400.0 * depth - 0.5 * depth;
            let mut s = subject(i, Transform::from_xyz(x, 0.0, -depth), Vec3::splat(1.5));
            s.textures = MaterialTextures::only_base_color(Some(i % 32));
            s.mesh = Some(i % 2);
            s
        })
        .collect();
    let index = PlacementIndex::new(subjects);
    let volume = view.culling_volume();
    let mut calls = 0;
    for group in &index.groups {
        let expected = index
            .subjects
            .iter()
            .filter(|s| s.textures == group.textures && s.mesh == group.mesh)
            .map(|s| {
                view.pixels(&s.bounds)
                    .expect("deliberately visible placement")
            })
            .max()
            .unwrap();
        let actual = index.maximum(group, volume.as_ref(), 0, |s| {
            calls += 1;
            view.pixels(s)
        });
        assert_eq!(expected, actual);
    }
    eprintln!("{calls} exact projections of {}", index.subjects.len());
    assert!(
        calls < index.subjects.len() / 8,
        "{calls} exact projections of {}",
        index.subjects.len()
    );
}

#[test]
fn every_subtree_bound_encloses_its_exact_maximum() {
    fn check(
        index: &PlacementIndex,
        i: usize,
        members: &[PlacementSubject],
        view: &TextureView,
        volume: &CullingVolume,
    ) -> u32 {
        let node = &index.nodes[i];
        let exact = if let Some(right) = node.right {
            let (left, other) = members.split_at(members.len() / 2);
            check(index, i + 1, left, view, volume).max(check(
                index,
                right.get(),
                other,
                view,
                volume,
            ))
        } else {
            members
                .iter()
                .filter_map(|subject| view.pixels(&subject.bounds))
                .max()
                .unwrap_or(0)
        };
        let (_, upper) = volume.pixel_bound(node.bounds, node.max_diameter, node.max_widths);
        assert!(
            upper >= exact,
            "subtree {i}: {upper} < {exact}, bounds {:?}",
            node.bounds
        );
        exact
    }
    for scale in [1e-3, 1.0, 1e8, 1e27, 1e35] {
        let origin = Vec3::new(45.0, -32.0, 7.0) * scale;
        let mut subjects = Vec::new();
        for i in 0..1024 {
            let p = Vec3::new(
                (i * 19 % 127) as f32 - 63.0,
                (i * 37 % 57) as f32 - 28.0,
                1.0 - (i * 13 % 130) as f32,
            );
            let pose = Transform::from_translation(origin + p * scale)
                .with_rotation(Quat::from_rotation_y(p.x));
            let size = if i % 11 == 0 {
                Vec3::ZERO
            } else {
                Vec3::new(1.01, 0.07, 4.94) * scale
            };
            let mut s = subject(i, pose, size);
            s.textures = MaterialTextures::only_base_color(Some(0));
            s.mesh = None;
            subjects.push(s);
        }
        let index = PlacementIndex::new(subjects);
        let eye = Transform::from_translation(origin).with_rotation(Quat::from_euler(
            EulerRot::YXZ,
            0.11,
            -0.23,
            0.031,
        ));
        for view in [
            TextureView::main(eye, UVec2::new(801, 601)),
            TextureView::main(eye, UVec2::splat(u32::MAX)),
            portal_view(true),
        ] {
            check(
                &index,
                index.groups[0].root,
                &index.subjects[index.groups[0].subjects.clone()],
                &view,
                &view.culling_volume().unwrap(),
            );
        }
    }
}

#[test]
fn placement_ray_picks_no_slot_primitives_and_resolves_closest_and_equal_hits() {
    let make = || {
        (0..24)
            .map(|ordinal| {
                let center = match ordinal {
                    0 | 8 | 11 => Vec3::new(0.0, 0.0, -6.0),
                    2 => Vec3::new(0.0, 0.0, -8.0),
                    _ => Vec3::new(3.0 + ordinal as f32, 0.0, -6.0),
                };
                let mut s = subject(0, Transform::from_translation(center), Vec3::splat(2.0));
                if ordinal == 0 || ordinal >= 10 {
                    s.textures = MaterialTextures::only_base_color(None);
                    s.mesh = None;
                }
                s
            })
            .collect()
    };
    let runtime = PlacementIndex::new(make());
    let authoring = PlacementIndex::authoring(make());
    let ray = Ray3d::new(Vec3::ZERO, Dir3::NEG_Z);
    assert!(!runtime.is_pickable());
    assert_eq!(runtime.pick(ray, 8.0), None);
    assert!(authoring.is_pickable());
    assert_eq!(authoring.pick(ray, 5.0), Some(0));
    assert_eq!(authoring.pick(ray, 5.0_f32.next_down()), None);
    assert_eq!(
        authoring.pick(Ray3d::new(Vec3::new(0.0, 0.0, -6.0), Dir3::Y), 0.0),
        Some(0)
    );
    for ordinal in 0..24 {
        assert_eq!(
            runtime.subject(ordinal).bounds.center,
            authoring.subject(ordinal).bounds.center
        );
    }
    assert_eq!(runtime.groups.len() + 1, authoring.groups.len());
    assert_eq!(runtime.groups[0].root, authoring.groups[0].root);
    assert_eq!(runtime.groups[0].subjects, authoring.groups[0].subjects);
    for (a, b) in runtime.nodes.iter().zip(&authoring.nodes) {
        assert_eq!(a.bounds, b.bounds);
        assert_eq!(a.right, b.right);
    }
}

#[test]
fn placement_ray_handles_parallel_boundaries_and_unbounded_nodes() {
    let mut subjects = (0..9)
        .map(|ordinal| {
            let x = if ordinal == 0 {
                0.0
            } else {
                ordinal as f32 * 4.0
            };
            subject(0, Transform::from_xyz(x, 0.0, -6.0), Vec3::splat(2.0))
        })
        .collect::<Vec<_>>();
    subjects.push(subject(
        0,
        Transform::from_xyz(f32::MAX, 0.0, -6.0),
        Vec3::splat(f32::MAX),
    ));
    let index = PlacementIndex::authoring(subjects);
    assert!(!index.nodes[0].bounds[0].is_finite());
    for signed_zero in [0.0, -0.0] {
        let parallel = Dir3::new(Vec3::new(signed_zero, 0.0, -1.0)).unwrap();
        let tangent = Ray3d::new(Vec3::new(1.0, 1.0, 0.0), parallel);
        assert_eq!(index.pick(tangent, 5.0), Some(0));
        assert_eq!(index.pick(tangent, f32::NAN), None);
        assert_eq!(index.pick(tangent, -1.0), None);
        let outside = Ray3d::new(Vec3::new(1.0_f32.next_up(), 1.0, 0.0), parallel);
        assert_eq!(index.pick(outside, f32::INFINITY), None);
    }
    assert_eq!(index.pick(Ray3d::new(Vec3::ZERO, Dir3::Z), 12.0), None);
    assert_eq!(index.pick(Ray3d::new(Vec3::NAN, Dir3::X), 12.0), None);
}

#[test]
fn placement_ray_computes_distances_beyond_f32_coordinate_differences() {
    let index = PlacementIndex::authoring(vec![
        subject(0, Transform::from_xyz(3.0e38, 0.0, 0.0), Vec3::ZERO),
        subject(0, Transform::from_xyz(2.0e38, 0.0, 0.0), Vec3::ZERO),
    ]);
    let ray = Ray3d::new(Vec3::new(-2.0e38, 0.0, 0.0), Dir3::X);
    assert_eq!(index.pick(ray, f32::MAX), None);
    assert_eq!(index.pick(ray, f32::INFINITY), Some(1));
}

// Independent face intersection oracle over the original authored order.
fn flat_pick(bounds: &[[Vec3; 2]], ray: Ray3d, limit: f32) -> Option<usize> {
    let origin = ray.origin.as_dvec3();
    let direction = ray.direction.as_dvec3();
    let mut best = None;
    let mut nearest = f64::from(limit);
    for (ordinal, &[min, max]) in bounds.iter().enumerate() {
        if !min.is_finite() || !max.is_finite() {
            continue;
        }
        let min = min.as_dvec3();
        let max = max.as_dvec3();
        let contains = |point: DVec3| point.cmpge(min).all() && point.cmple(max).all();
        if contains(origin) {
            return Some(ordinal);
        }
        for axis in 0..3 {
            if direction[axis] == 0.0 {
                continue;
            }
            let face = if direction[axis] > 0.0 { min } else { max };
            let distance = (face[axis] - origin[axis]) / direction[axis];
            if distance < 0.0 || distance > nearest || (distance == nearest && best.is_some()) {
                continue;
            }
            let mut point = origin + direction * distance;
            point[axis] = face[axis];
            if contains(point) {
                nearest = distance;
                best = Some(ordinal);
            }
        }
    }
    best
}

#[test]
#[ignore = "200k placement CPU measurement"]
fn placement_ray_200k_matches_flat_oracle() {
    use std::time::Instant;

    const PLACEMENTS: usize = 200_000;
    const RAYS: usize = 120;
    let center = |i| {
        Vec3::new(
            (i % 500) as f32 * 4.0,
            ((i / 500) % 40) as f32 * 4.0,
            (i / 20_000) as f32 * 4.0,
        )
    };
    let authored: Vec<_> = (0..PLACEMENTS)
        .map(|ordinal| {
            let mut s = subject(
                ordinal % 11,
                Transform::from_translation(center(ordinal)),
                Vec3::splat(2.0),
            );
            if ordinal % 5 == 0 {
                s.textures = MaterialTextures::only_base_color(None);
                s.mesh = None;
            }
            s
        })
        .collect();
    let bounds: Vec<_> = authored.iter().map(|s| s.bounds.world_bounds()).collect();
    let start = Instant::now();
    let index = PlacementIndex::authoring(authored);
    let build = start.elapsed();
    let rays: Vec<_> = (0..RAYS)
        .map(|i| {
            let position = center((i * 5713) % PLACEMENTS);
            let offset = match i % 3 {
                0 => Vec3::new(0.0, 0.0, -1.5),
                1 => Vec3::new(1.5, 0.0, -1.5),
                _ => Vec3::splat(-2.0),
            };
            let direction = if i % 3 == 2 {
                Dir3::new(-offset).unwrap()
            } else {
                Dir3::Z
            };
            Ray3d::new(position + offset, direction)
        })
        .collect();
    let start = Instant::now();
    let actual: Vec<_> = rays.iter().map(|&ray| index.pick(ray, 50.0)).collect();
    let bvh = start.elapsed();
    let start = Instant::now();
    let expected: Vec<_> = rays
        .iter()
        .map(|&ray| flat_pick(&bounds, ray, 50.0))
        .collect();
    let flat = start.elapsed();
    assert_eq!(actual, expected);
    let mut tested = 0;
    for (&ray, result) in rays.iter().zip(&actual) {
        assert_eq!(index.pick_with(ray, 50.0, &mut || tested += 1), *result);
    }
    let hits = actual.iter().flatten().count();
    assert_eq!(hits, 80);
    assert!(tested < PLACEMENTS);
    eprintln!(
        "{PLACEMENTS} authored placements, {} nodes, {} groups, {RAYS} rays ({hits} hits): build {build:?}, BVH {bvh:?} ({tested} subject bounds), flat {flat:?} ({} subject bounds)",
        index.nodes.len(),
        index.groups.len(),
        PLACEMENTS * RAYS,
    );
}
