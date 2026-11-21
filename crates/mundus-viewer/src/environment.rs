use bevy::{
    asset::RenderAssetUsages,
    image::{ImageAddressMode, ImageSampler, ImageSamplerDescriptor},
    light::{CascadeShadowConfig, CascadeShadowConfigBuilder},
    math::{Affine2, DVec3},
    mesh::Indices,
    prelude::*,
    render::render_resource::{Extent3d, PrimitiveTopology, TextureDimension, TextureFormat},
};
use mundus_world::{Sun, WaterSurface};

use crate::config::{ExteriorView, ExteriorWater};

#[derive(Resource, Default)]
pub struct EnvironmentControls {
    pub scripted_seconds: Option<f32>,
    pub shadow_override: Option<bool>,
}

#[derive(Component)]
pub struct AuthoredShadows(bool);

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

pub fn sunlight(sun: &Sun, exterior: ExteriorView) -> impl Bundle {
    let [r, g, b] = sun.color;
    (
        DirectionalLight {
            color: Color::srgb(r, g, b),
            illuminance: sun.illuminance,
            shadow_maps_enabled: sun.shadows,
            ..default()
        },
        Transform::IDENTITY.looking_to(
            Vec3::from_array(sun.direction)
                .as_dvec3()
                .normalize()
                .as_vec3(),
            Vec3::Y,
        ),
        shadow_cascades(sun.shadow_distance, exterior),
        AuthoredShadows(sun.shadows),
    )
}

/// XZ flow in metres/second and the wavelength of one normal-map tile in metres.
#[derive(Component)]
pub struct WaterFlow {
    velocity: [f32; 2],
    tile_size: f32,
}

impl WaterFlow {
    fn uv_transform(&self, seconds: f64) -> Affine2 {
        let phase = self.velocity.map(|velocity| {
            let tile = f64::from(self.tile_size);
            ((-f64::from(velocity) * seconds).rem_euclid(tile) / tile) as f32
        });
        Affine2::from_translation(Vec2::from_array(phase))
    }
}

pub fn update(
    time: Res<Time>,
    controls: Res<EnvironmentControls>,
    mut lights: Query<(&AuthoredShadows, &mut DirectionalLight)>,
    surfaces: Query<(&WaterFlow, &MeshMaterial3d<StandardMaterial>)>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    for (authored, mut light) in &mut lights {
        let enabled = controls.shadow_override.unwrap_or(authored.0);
        if enabled != light.shadow_maps_enabled {
            light.shadow_maps_enabled = enabled;
        }
    }
    let seconds = controls
        .scripted_seconds
        .map_or_else(|| time.elapsed_secs_f64(), f64::from);
    for (flow, handle) in &surfaces {
        let uv = flow.uv_transform(seconds);
        if materials.get(handle).is_some_and(|m| m.uv_transform != uv)
            && let Some(mut material) = materials.get_mut(handle)
        {
            material.uv_transform = uv;
        }
    }
}

#[derive(Resource)]
pub struct WaterNormals(pub Handle<Image>);

impl FromWorld for WaterNormals {
    fn from_world(world: &mut World) -> Self {
        // Exterior lighting is opt-in and can show large, minified bodies of water.
        // Keep the original single-level sampling for the legacy appearance.
        let view = world
            .get_resource::<ExteriorView>()
            .copied()
            .unwrap_or_default();
        Self(
            world
                .resource_mut::<Assets<Image>>()
                .add(water_normal_image(view.atmosphere.is_some(), view.water)),
        )
    }
}

fn exterior_water_normal(u: f32, v: f32, water: ExteriorWater) -> Vec3 {
    // Integer wave vectors make each direction periodic across the authored
    // metre-scale tile. The coefficients control slope, so selecting a shorter
    // wavelength does not implicitly make a wave steeper.
    let wave =
        |x: f32, z: f32, phase: f32| Vec2::new(x, z).normalize() * (x * u + z * v + phase).cos();
    let broad = wave(1.0, 2.0, 0.0) * 0.60 + wave(3.0, -1.0, 0.6) * 0.40;
    let ripple = wave(12.0, 7.0, 1.3) * 0.55 + wave(8.0, -15.0, 2.1) * 0.45;
    let slope = broad * water.broad_wave_slope + ripple * water.ripple_slope;
    Vec3::new(-slope.x, -slope.y, 1.0).normalize()
}

fn water_normal_image(atmosphere: bool, water: Option<ExteriorWater>) -> Image {
    fn texel(normal: Vec3) -> [u8; 4] {
        let [r, g, b] = normal
            .to_array()
            .map(|c| ((c * 0.5 + 0.5) * 255.0).round() as u8);
        [r, g, b, 255]
    }

    // Different integer frequencies give the tangent-space ripples a seamless tile.
    let mipmapped = atmosphere || water.is_some();
    let side = if water.is_some() { 128 } else { 64 };
    let mut pixels = Vec::with_capacity((side * side * 4) as usize);
    let mut means = Vec::with_capacity(if mipmapped { (side * side) as usize } else { 0 });
    for z in 0..side {
        for x in 0..side {
            let u = std::f32::consts::TAU * x as f32 / side as f32;
            let v = std::f32::consts::TAU * z as f32 / side as f32;
            let n = if let Some(water) = water {
                exterior_water_normal(u, v, water)
            } else {
                let a = (u + 2.0 * v).cos();
                let b = (3.0 * u - v).cos();
                Vec3::new(0.28 * a + 0.30 * b, 0.56 * a - 0.10 * b, 1.0).normalize()
            };
            pixels.extend(texel(n));
            if mipmapped {
                means.push(n);
            }
        }
    }

    let mut mip_count = 1;
    let mut size = side as usize;
    while mipmapped && size > 1 {
        let mut lower = Vec::with_capacity((size / 2).pow(2));
        for z in (0..size).step_by(2) {
            for x in (0..size).step_by(2) {
                let i = z * size + x;
                let mean = (means[i] + means[i + 1] + means[i + size] + means[i + size + 1]) * 0.25;
                // Keep this mean unnormalized for the next level so that each
                // base texel has equal weight. Normalize only the stored normal.
                pixels.extend(texel(mean.normalize()));
                lower.push(mean);
            }
        }
        means = lower;
        size /= 2;
        mip_count += 1;
    }

    let mut image = Image::new_uninit(
        Extent3d {
            width: side,
            height: side,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        TextureFormat::Rgba8Unorm,
        RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_descriptor.mip_level_count = mip_count;
    image.data = Some(pixels);
    image.sampler = ImageSampler::Descriptor(ImageSamplerDescriptor {
        address_mode_u: ImageAddressMode::Repeat,
        address_mode_v: ImageAddressMode::Repeat,
        ..ImageSamplerDescriptor::linear()
    });
    image
}

pub fn water(surface: WaterSurface) -> Result<(Mesh, StandardMaterial, WaterFlow), String> {
    // Translate by a whole number of tiles near the first vertex. Keep
    // texture phase across adjacent surfaces while preserving local UV precision.
    let anchor = surface.vertices[surface.triangles[0][0] as usize].map(f64::from);
    let tile = f64::from(surface.wave_scale);
    let uv = surface
        .vertices
        .iter()
        .map(|p| {
            let uv = [0, 2].map(|i| {
                ((f64::from(p[i]) - anchor[i] + anchor[i].rem_euclid(tile)) / tile) as f32
            });
            if uv.iter().all(|c| c.is_finite()) {
                Ok(uv)
            } else {
                Err(format!("water {} exceeds the GPU UV range", surface.id))
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    // The mesh shares vertices between sloped faces. Accumulate area-weighted
    // face normals in f64, including for triangles much smaller than one metre.
    let mut sums = vec![DVec3::ZERO; surface.vertices.len()];
    for triangle in &surface.triangles {
        let [a, b, c] = triangle.map(|i| Vec3::from(surface.vertices[i as usize]).as_dvec3());
        let normal = (b - a).cross(c - a);
        for &index in triangle {
            sums[index as usize] += normal;
        }
    }
    let mut normals = Vec::with_capacity(sums.len());
    let mut tangents = Vec::with_capacity(sums.len());
    for sum in sums {
        // An unreferenced vertex has no incident face and does not draw.
        let normal = sum.try_normalize().unwrap_or(DVec3::Y);
        // U follows +X at constant Z. The bitangent along +Z is left-handed.
        let tangent = DVec3::new(normal.y, -normal.x, 0.0) / normal.y.hypot(normal.x);
        normals.push(normal.as_vec3().to_array());
        tangents.push(tangent.as_vec3().extend(-1.0).to_array());
    }
    let mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, surface.vertices)
    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
    .with_inserted_attribute(Mesh::ATTRIBUTE_TANGENT, tangents)
    .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, uv)
    .with_inserted_indices(Indices::U32(
        surface.triangles.into_iter().flatten().collect(),
    ));
    let [r, g, b] = surface.color;
    let material = StandardMaterial {
        base_color: Color::srgba(r, g, b, surface.opacity),
        alpha_mode: AlphaMode::Blend,
        perceptual_roughness: 0.24,
        reflectance: 0.45,
        double_sided: true,
        cull_mode: None,
        ..default()
    };
    Ok((
        mesh,
        material,
        WaterFlow {
            velocity: surface.flow,
            tile_size: surface.wave_scale,
        },
    ))
}

#[cfg(test)]
mod tests;
