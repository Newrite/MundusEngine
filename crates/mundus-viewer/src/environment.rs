use bevy::{
    asset::RenderAssetUsages,
    light::{CascadeShadowConfig, CascadeShadowConfigBuilder},
    math::DVec3,
    mesh::Indices,
    pbr::ContactShadows,
    prelude::*,
    render::render_resource::PrimitiveTopology,
};
use bevy_water::water::material::{StandardWaterMaterial, WaterMaterial};
use mundus_world::{AuthoredPointLight, AuthoredSpotLight, Sun, WaterSurface};

use crate::{config::ExteriorView, render::MainEye};

#[derive(Resource, Default)]
pub struct EnvironmentControls {
    pub scripted_seconds: Option<f32>,
    pub shadow_override: Option<bool>,
}

#[derive(Component)]
pub struct AuthoredShadows(pub(crate) bool);

#[derive(Component)]
pub(crate) struct AuthoredVolumetricSpot;

fn shadow_cascades(shadow_distance: f32, exterior: ExteriorView) -> CascadeShadowConfig {
    let (camera_far, cascade_count, first_cascade_far) = exterior.shadows.map_or_else(
        || (PerspectiveProjection::default().far, 2, 10.0),
        |shadows| {
            (
                exterior.main_far(),
                shadows.cascade_count,
                shadows.first_cascade_far_meters,
            )
        },
    );
    let distance = shadow_distance.clamp(crate::portal::MAIN_NEAR, camera_far);
    let mut cascades = CascadeShadowConfigBuilder {
        num_cascades: if distance > first_cascade_far {
            cascade_count
        } else {
            1
        },
        minimum_distance: 0.0,
        maximum_distance: distance,
        first_cascade_far_bound: first_cascade_far,
        ..default()
    }
    .build();
    if exterior.shadows.is_some() {
        // Bevy's geometric spacing can round past the camera far plane or produce
        // coincident splits when the range barely extends beyond the first cascade.
        *cascades.bounds.last_mut().unwrap() = distance;
        if cascades
            .bounds
            .windows(2)
            .any(|pair| pair[0].partial_cmp(&pair[1]) != Some(std::cmp::Ordering::Less))
        {
            cascades.bounds.truncate(1);
            cascades.bounds[0] = distance;
        }
    }
    cascades
}

pub(crate) fn sun_transform(sun: &Sun) -> Transform {
    Transform::IDENTITY.looking_to(
        Vec3::from_array(sun.direction)
            .as_dvec3()
            .normalize()
            .as_vec3(),
        Vec3::Y,
    )
}

pub fn sunlight(sun: &Sun, exterior: ExteriorView) -> impl Bundle {
    let [r, g, b] = sun.color;
    (
        DirectionalLight {
            color: Color::srgb(r, g, b),
            illuminance: sun.illuminance,
            shadow_maps_enabled: sun.shadows,
            ..default()
        },
        sun_transform(sun),
        shadow_cascades(sun.shadow_distance, exterior),
        AuthoredShadows(sun.shadows),
    )
}

pub(crate) fn point_light(point: &AuthoredPointLight) -> impl Bundle {
    let [r, g, b] = point.color;
    (
        Name::new(point.id.clone()),
        AuthoredShadows(point.shadows),
        PointLight {
            color: Color::srgb(r, g, b),
            intensity: point.lumens,
            range: point.range_meters,
            shadow_maps_enabled: point.shadows,
            shadow_map_near_z: PointLight::default()
                .shadow_map_near_z
                .min(point.range_meters * 0.1),
            ..default()
        },
        Transform::from_translation(Vec3::from_array(point.position)),
    )
}

pub(crate) fn spotlight(spot: &AuthoredSpotLight, managed_shadow: bool) -> impl Bundle {
    let [r, g, b] = spot.color;
    let direction = Vec3::from_array(spot.direction)
        .as_dvec3()
        .normalize()
        .as_vec3();
    (
        Name::new(spot.id.clone()),
        AuthoredShadows(spot.shadows),
        SpotLight {
            color: Color::srgb(r, g, b),
            intensity: spot.lumens,
            range: spot.range_meters,
            inner_angle: spot.inner_angle_degrees.to_radians(),
            outer_angle: spot.outer_angle_degrees.to_radians(),
            shadow_maps_enabled: spot.shadows && !managed_shadow,
            shadow_map_near_z: SpotLight::default()
                .shadow_map_near_z
                .min(spot.range_meters * 0.1),
            ..default()
        },
        Transform::IDENTITY
            .with_translation(Vec3::from_array(spot.position))
            .looking_to(direction, Vec3::Y),
    )
}

pub fn update(
    controls: Res<EnvironmentControls>,
    main_contact_shadows: Option<Single<&ContactShadows, With<MainEye>>>,
    mut lights: Query<(&AuthoredShadows, &mut DirectionalLight)>,
    surfaces: Query<&MeshMaterial3d<StandardWaterMaterial>>,
    mut materials: ResMut<Assets<StandardWaterMaterial>>,
) {
    for (authored, mut light) in &mut lights {
        let enabled = controls.shadow_override.unwrap_or(authored.0);
        if enabled != light.shadow_maps_enabled {
            light.shadow_maps_enabled = enabled;
        }
        let contact_enabled = enabled && main_contact_shadows.is_some();
        if contact_enabled != light.contact_shadows_enabled {
            light.contact_shadows_enabled = contact_enabled;
        }
    }
    if controls.scripted_seconds.is_some() || controls.is_changed() {
        for handle in &surfaces {
            if materials.get(handle).is_some_and(|material| {
                material.extension.wave_time_override != controls.scripted_seconds
            }) && let Some(mut material) = materials.get_mut(handle)
            {
                material.extension.wave_time_override = controls.scripted_seconds;
            }
        }
    }
}

pub fn water(surface: WaterSurface) -> Result<(Mesh, StandardWaterMaterial), String> {
    // The upstream main wave repeats approximately every 20 coordinate units.
    // A common XZ origin keeps neighboring surfaces with the same settings in phase.
    let scale = 20.0 / f64::from(surface.wave_scale);
    // Leave headroom for the wrapped Bevy shader clock and the fractal noise transforms.
    let wave_coordinate = |value: f32, headroom: f64| {
        let coordinate = f64::from(value) * scale;
        if ((coordinate * headroom) as f32).is_finite() {
            Ok(coordinate as f32)
        } else {
            Err(format!(
                "water {} exceeds the GPU wave coordinate range",
                surface.id
            ))
        }
    };
    let flow = Vec2::new(
        wave_coordinate(surface.flow[0], 3600.0 * 4096.0)?,
        wave_coordinate(surface.flow[1], 3600.0 * 4096.0)?,
    );
    let uv = surface
        .vertices
        .iter()
        .map(|p| {
            Ok([
                wave_coordinate(p[0], 4096.0)?,
                wave_coordinate(p[2], 4096.0)?,
            ])
        })
        .collect::<Result<Vec<_>, String>>()?;

    // Shared vertices retain smooth, area-weighted normals on the authored slope.
    let mut sums = vec![DVec3::ZERO; surface.vertices.len()];
    for triangle in &surface.triangles {
        let [a, b, c] =
            triangle.map(|i| DVec3::from_array(surface.vertices[i as usize].map(f64::from)));
        let normal = (b - a).cross(c - a);
        for &index in triangle {
            sums[index as usize] += normal;
        }
    }
    let normals = sums
        .into_iter()
        .map(|normal| {
            normal
                .try_normalize()
                .unwrap_or(DVec3::Y)
                .as_vec3()
                .to_array()
        })
        .collect::<Vec<_>>();
    let mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, surface.vertices)
    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
    .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, uv)
    .with_inserted_indices(Indices::U32(
        surface.triangles.into_iter().flatten().collect(),
    ));
    let [r, g, b] = surface.color;
    let direction = Vec2::from_array(surface.flow)
        .as_dvec2()
        .try_normalize()
        .map_or(Vec2::X, |v| v.as_vec2());
    let material = StandardWaterMaterial {
        base: StandardMaterial {
            base_color: Color::srgba(r, g, b, surface.opacity),
            alpha_mode: AlphaMode::Blend,
            perceptual_roughness: 0.24,
            reflectance: 0.45,
            double_sided: true,
            cull_mode: None,
            ..default()
        },
        extension: WaterMaterial {
            deep_color: Color::WHITE,
            shallow_color: Color::WHITE,
            amplitude: surface.wave_scale * 0.1,
            wave_dir_a: direction,
            wave_dir_b: direction,
            flow: Some(flow),
            quality: 2,
            ..default()
        },
    };
    Ok((mesh, material))
}

#[cfg(test)]
mod tests;
