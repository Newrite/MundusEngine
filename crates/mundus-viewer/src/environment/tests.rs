use super::*;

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
    assert_eq!(
        mesh.attribute(Mesh::ATTRIBUTE_POSITION)
            .unwrap()
            .as_float3()
            .unwrap(),
        surface.vertices,
    );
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
