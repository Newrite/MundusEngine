use super::*;
use mundus_world::{GrassPatch, Terrain, TerrainSample};

fn grass(
    patches: Vec<GrassPatch>,
    terrain: &Terrain,
    publish: impl FnMut(Mesh, StandardMaterial),
) -> GrassCounts {
    super::grass(
        &GrassPatchIndex::new(patches),
        [[0.; 2], [1.; 2]],
        [0; 2],
        128,
        false,
        |xz| terrain.surface_at(xz),
        publish,
    )
}

fn patch() -> GrassPatch {
    GrassPatch {
        id: "meadow".into(),
        min: [0.0; 2],
        max: [1.0; 2],
        density: 100.0,
        seed: 123,
        blade_height: [0.12, 0.25],
        blade_width: 0.04,
        color: [0.1, 0.4, 0.2],
        terrain_materials: vec![],
    }
}

#[test]
fn opt_in_grass_anchors_repeat_per_blade_and_follow_the_material_mask() {
    let mut patch = patch();
    patch.terrain_materials = vec![7];
    let patches = GrassPatchIndex::new(vec![patch]);
    let counts = super::grass(
        &patches,
        [[0.0; 2], [1.0; 2]],
        [0; 2],
        100,
        true,
        |[x, _]| {
            Some(TerrainSurface {
                height: 0.0,
                material: if x < 0.5 { 7 } else { 2 },
            })
        },
        |mesh, _| {
            let Some(bevy::mesh::VertexAttributeValues::Float32x2(anchors)) =
                mesh.attribute(Mesh::ATTRIBUTE_UV_0)
            else {
                panic!("expected opt-in world-space blade roots");
            };
            let vertices = mesh
                .attribute(Mesh::ATTRIBUTE_POSITION)
                .unwrap()
                .as_float3()
                .unwrap();
            let anchors = anchors.as_chunks::<3>();
            assert!(anchors.1.is_empty());
            for (roots, points) in anchors.0.iter().zip(vertices.as_chunks::<3>().0) {
                assert_eq!(roots, &[roots[0]; 3]);
                assert!(roots[0][0] < 0.5);
                assert!((roots[0][0] - (points[0][0] + points[1][0]) * 0.5).abs() < 1e-6);
                assert!((roots[0][1] - (points[0][2] + points[1][2]) * 0.5).abs() < 1e-6);
            }
        },
    );
    assert!((1..counts.candidates).contains(&counts.blades));
}

fn terrain() -> Terrain {
    Terrain {
        origin: [0.0; 2],
        spacing: 1.0,
        dimensions: [2, 2],
        samples: [(0.0, 1), (2.0, 2), (1.0, 1), (4.0, 2)]
            .map(|(height, material)| TerrainSample { height, material })
            .to_vec(),
    }
}

fn positions(mesh: &Mesh) -> &[[f32; 3]] {
    mesh.attribute(Mesh::ATTRIBUTE_POSITION)
        .unwrap()
        .as_float3()
        .unwrap()
}

fn roots(terrain: &Terrain, patch: GrassPatch) -> Vec<Vec3> {
    let mut roots = Vec::new();
    let counts = grass(vec![patch], terrain, |mesh, _| {
        for blade in positions(&mesh).as_chunks::<3>().0 {
            let root = (Vec3::from(blade[0]) + Vec3::from(blade[1])) * 0.5;
            assert!((root.y - terrain.surface_at([root.x, root.z]).unwrap().height).abs() < 1e-5);
            roots.push(root);
        }
    });
    assert_eq!(counts.blades, roots.len());
    roots
}

#[test]
fn deterministic_grass_follows_surface_and_material_edits() {
    let mut terrain = terrain();
    let mut patch = patch();
    let all = roots(&terrain, patch.clone());
    assert_eq!(all.len(), 100);
    assert_eq!(all, roots(&terrain, patch.clone()));
    patch.terrain_materials.push(1);
    let accepted = roots(&terrain, patch.clone());
    assert!(!accepted.is_empty() && accepted.len() < all.len());
    assert_eq!(
        accepted,
        all.iter()
            .copied()
            .filter(|p| terrain.surface_at([p.x, p.z]).unwrap().material == 1)
            .collect::<Vec<_>>()
    );

    for sample in &mut terrain.samples {
        sample.height += 1.0;
        sample.material = 2;
    }
    assert!(roots(&terrain, patch.clone()).is_empty());
    patch.terrain_materials.clear();
    let edited = roots(&terrain, patch);
    assert_eq!(edited.len(), all.len());
    for (old, new) in all.iter().zip(edited) {
        assert_eq!(old.x, new.x);
        assert_eq!(old.z, new.z);
        assert!((old.y + 1.0 - new.y).abs() < 1e-5);
    }
}

#[test]
fn grass_meshes_split_at_representable_draws_without_losing_the_remainder() {
    for anchors in [false, true] {
        let capacity = super::blade_mesh_batches(usize::MAX, anchors)
            .next()
            .unwrap();
        assert!(u32::try_from(capacity * 3).is_ok());
        assert!(capacity * super::blade_bytes(anchors) <= isize::MAX as usize);
        assert_eq!(
            super::blade_mesh_batches(capacity + 3, anchors).collect::<Vec<_>>(),
            [capacity, 3]
        );
        assert_eq!(super::blade_mesh_batches(0, anchors).next(), None);
    }
}

#[test]
fn reserving_the_rounded_population_preserves_authored_patch_allocation() {
    let mut a = patch();
    a.density = 1.5;
    let mut b = patch();
    b.density = 1.9;
    b.seed += 1;
    let patches = GrassPatchIndex::new(vec![a, b]);
    let terrain = terrain();
    let generate = |limit| {
        let mut batches = Vec::new();
        super::grass(
            &patches,
            [[0.; 2], [1.; 2]],
            [0; 2],
            limit,
            false,
            |xz| terrain.surface_at(xz),
            |mesh, _| batches.push(positions(&mesh).to_vec()),
        );
        batches
    };
    let rounded = generate(3);
    assert_eq!(rounded.iter().map(Vec::len).collect::<Vec<_>>(), [6, 3]);
    assert_eq!(rounded, generate(usize::MAX));
}

#[test]
fn extreme_densities_share_the_page_candidate_budget_before_sampling() {
    let mut dense = patch();
    dense.density = f32::MAX;
    let mut sizes = vec![];
    let counts = grass(vec![dense.clone(), dense], &terrain(), |mesh, _| {
        sizes.push(mesh.count_vertices());
    });
    let limit = 128;
    assert_eq!(counts.candidates, limit);
    assert_eq!(counts.blades, counts.candidates);
    assert_eq!(counts.meshes, 2);
    assert_eq!(sizes, [limit * 3 / 2; 2]);
}

#[test]
fn sloped_water_keeps_authored_geometry_and_maps_to_upstream_water() {
    let surface = WaterSurface {
        id: "run".into(),
        vertices: vec![[5.0, 0.4, 1.0], [5.0, 0.6, 3.0], [8.0, 0.6, 3.0]],
        triangles: vec![[0, 1, 2]],
        color: [0.1, 0.3, 0.4],
        opacity: 0.65,
        flow: [1.0, -0.5],
        wave_scale: 2.0,
    };
    let (mesh, material) = water(surface.clone()).unwrap();
    assert_eq!(positions(&mesh), surface.vertices);
    assert_eq!(
        mesh.indices().unwrap().iter().collect::<Vec<_>>(),
        [0, 1, 2]
    );
    let normals = mesh
        .attribute(Mesh::ATTRIBUTE_NORMAL)
        .unwrap()
        .as_float3()
        .unwrap();
    let Some(bevy::mesh::VertexAttributeValues::Float32x2(wave_coordinates)) =
        mesh.attribute(Mesh::ATTRIBUTE_UV_0)
    else {
        panic!("expected wave coordinates");
    };
    assert_eq!(
        wave_coordinates,
        &[[50.0, 10.0], [50.0, 30.0], [80.0, 30.0]]
    );
    assert!(!<StandardWaterMaterial as Material>::enable_prepass());
    assert!(!<StandardWaterMaterial as Material>::enable_shadows());
    let expected = Vec3::new(0.0, 1.0, -0.1).normalize();
    assert!(
        normals
            .iter()
            .all(|&n| Vec3::from(n).abs_diff_eq(expected, 1e-6))
    );
    assert_eq!(material.base.alpha_mode, AlphaMode::Blend);
    assert!(material.base.double_sided);
    assert_eq!(material.base.base_color, Color::srgba(0.1, 0.3, 0.4, 0.65));
    assert_eq!(material.extension.flow, Some(Vec2::new(10.0, -5.0)));
    assert!(
        material
            .extension
            .wave_dir_b
            .abs_diff_eq(Vec2::new(1.0, -0.5).normalize(), 1e-6)
    );
    assert_eq!(material.extension.wave_time_override, None);

    let mut unrepresentable = surface;
    unrepresentable.wave_scale = f32::from_bits(1);
    assert!(matches!(water(unrepresentable), Err(e) if e.contains("GPU wave coordinate range")));
}

#[test]
fn only_terrain_overlap_spends_the_grass_budget() {
    let mut outside = patch();
    outside.min = [2.0, 0.0];
    outside.max = [f32::MAX, f32::MAX];
    outside.density = f32::MAX;
    let mut partial = patch();
    partial.min[0] = -1.0e20;
    partial.max[0] = 0.5;
    let counts = grass(vec![outside, partial], &terrain(), |mesh, _| {
        assert_eq!(mesh.count_vertices(), 150);
    });
    assert_eq!(
        (counts.candidates, counts.blades, counts.meshes),
        (50, 50, 1)
    );
}

#[test]
fn unrepresentable_grass_is_counted_and_never_uploaded() {
    let mut terrain = terrain();
    let mut patch = patch();
    for sample in &mut terrain.samples {
        sample.height = f32::MAX;
    }
    for height in [1.0, f32::MAX] {
        patch.blade_height = [height; 2];
        let counts = grass(vec![patch.clone()], &terrain, |_, _| {
            panic!("invalid blade uploaded")
        });
        assert_eq!(counts.unrepresentable, 100);
        assert_eq!(counts.meshes, 0);
    }
    for sample in &mut terrain.samples {
        sample.height = 0.0;
    }
    patch.blade_width = f32::from_bits(1);
    let counts = grass(vec![patch], &terrain, |_, _| {
        panic!("collapsed blade uploaded")
    });
    assert_eq!(counts.unrepresentable, 100);
}

#[test]
fn centimetre_water_faces_stay_sloped_and_scripted_phase_updates_live_materials() {
    use bevy::ecs::system::RunSystemOnce;

    let surface = WaterSurface {
        id: "ripple".into(),
        vertices: vec![[1.0, 0.0, 1.0], [1.0, 0.004, 1.01], [1.01, 0.001, 1.0]],
        triangles: vec![[0, 1, 2]],
        color: [1.0; 3],
        opacity: 0.5,
        wave_scale: 3.0,
        flow: [0.0; 2],
    };
    let (mesh, material) = water(surface).unwrap();
    let normals = mesh
        .attribute(Mesh::ATTRIBUTE_NORMAL)
        .unwrap()
        .as_float3()
        .unwrap();
    assert!(normals.iter().all(|normal| {
        let n = Vec3::from(*normal);
        n.is_normalized() && n.y > 0.0 && n.z < -0.1
    }));
    assert_eq!(material.extension.flow, Some(Vec2::ZERO));

    let mut world = World::new();
    world.init_resource::<EnvironmentControls>();
    world.init_resource::<Assets<StandardWaterMaterial>>();
    let handle = world
        .resource_mut::<Assets<StandardWaterMaterial>>()
        .add(material);
    world.spawn(MeshMaterial3d(handle.clone()));
    for expected in [Some(0.0), Some(1.75), None] {
        world.resource_mut::<EnvironmentControls>().scripted_seconds = expected;
        world.run_system_once(update).unwrap();
        let material = world
            .resource::<Assets<StandardWaterMaterial>>()
            .get(&handle)
            .unwrap();
        assert_eq!(material.extension.wave_time_override, expected);
    }
}

#[test]
fn cascade_bounds_remain_within_the_viewer_projection_range() {
    let mut world = World::new();
    for (authored, expected) in [
        (f32::from_bits(1), crate::portal::MAIN_NEAR),
        (40.0, 40.0),
        (f32::MAX, PerspectiveProjection::default().far),
    ] {
        let sun = Sun {
            direction: [0.0, -1.0, 0.0],
            color: [1.0; 3],
            illuminance: 100.0,
            shadows: true,
            shadow_distance: authored,
        };
        let entity = world.spawn(sunlight(&sun, ExteriorView::default()));
        assert_eq!(
            entity.get::<CascadeShadowConfig>().unwrap().bounds.last(),
            Some(&expected)
        );
    }
}

#[test]
fn exterior_shadow_cascades_respect_authored_range_and_main_far() {
    use crate::config::ExteriorShadows;

    let shadows = ExteriorShadows::default();
    let exterior = ExteriorView {
        camera_far_meters: Some(4800.0),
        shadows: Some(shadows),
        ..default()
    };
    let bounds = shadow_cascades(6000.0, exterior).bounds;
    assert_eq!(bounds.len(), shadows.cascade_count);
    if shadows.cascade_count > 1 {
        assert_eq!(bounds[0], 40.0);
    }
    assert!(bounds.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(bounds.last(), Some(&4800.0));
    assert_eq!(
        shadow_cascades(4200.0, exterior).bounds.last(),
        Some(&4200.0)
    );
    assert_eq!(shadow_cascades(20.0, exterior).bounds, [20.0]);
    let almost_first = shadows.first_cascade_far_meters.next_up();
    assert_eq!(
        shadow_cascades(almost_first, exterior).bounds,
        [almost_first]
    );

    let legacy = ExteriorView {
        shadows: None,
        ..exterior
    };
    assert_eq!(shadow_cascades(6000.0, legacy).bounds, [10.0, 1000.0]);
}
