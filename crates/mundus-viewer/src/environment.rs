use bevy::{
    asset::RenderAssetUsages,
    light::{CascadeShadowConfig, CascadeShadowConfigBuilder},
    math::DVec3,
    mesh::Indices,
    prelude::*,
    render::render_resource::PrimitiveTopology,
};
use bevy_water::water::material::{StandardWaterMaterial, WaterMaterial};
use mundus_world::{GrassPatchIndex, GrassPatchOverlap, Sun, TerrainSurface, WaterSurface};

use crate::config::ExteriorView;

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

pub fn update(
    controls: Res<EnvironmentControls>,
    mut lights: Query<(&AuthoredShadows, &mut DirectionalLight)>,
    surfaces: Query<&MeshMaterial3d<StandardWaterMaterial>>,
    mut materials: ResMut<Assets<StandardWaterMaterial>>,
) {
    for (authored, mut light) in &mut lights {
        let enabled = controls.shadow_override.unwrap_or(authored.0);
        if enabled != light.shadow_maps_enabled {
            light.shadow_maps_enabled = enabled;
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

#[derive(Default, Clone, Copy)]
pub struct GrassCounts {
    pub candidates: usize,
    pub blades: usize,
    pub meshes: usize,
    pub unrepresentable: usize,
}

pub const fn blade_bytes(include_anchors: bool) -> usize {
    // A triangle with a position and normal at each vertex, plus optional fade UVs.
    3 * (12 + 12 + if include_anchors { 8 } else { 0 })
}

fn blade_mesh_batches(count: usize, include_anchors: bool) -> impl Iterator<Item = usize> {
    // The draw's vertex count must fit u32 and the packed vertex Vec must fit isize bytes.
    let per_draw = (u32::MAX as usize / 3).min(isize::MAX as usize / blade_bytes(include_anchors));
    (0..count)
        .step_by(per_draw)
        .map(move |start| (count - start).min(per_draw))
}

pub fn grass(
    patches: &GrassPatchIndex,
    bounds: [[f32; 2]; 2],
    coord: [u32; 2],
    limit: usize,
    include_anchors: bool,
    surface_at: impl Fn([f32; 2]) -> Option<TerrainSurface>,
    mut publish: impl FnMut(Mesh, StandardMaterial),
) -> GrassCounts {
    if limit == 0 {
        return GrassCounts::default();
    }
    let overlaps = patches.clipped(bounds);
    let total = overlaps.total_population();
    // Preserve authored per-patch rounding when the entire population fits.
    let fraction = if total.round() <= limit as f64 {
        1.0
    } else {
        limit as f64 / total
    };
    let mut cumulative = 0.0;
    let mut counts = GrassCounts::default();
    overlaps.for_each(|overlap| {
        let GrassPatchOverlap {
            patch,
            min,
            max,
            population,
        } = overlap;
        cumulative += population;
        let through_patch = ((cumulative * fraction).round() as usize).min(limit);
        let count = through_patch - counts.candidates;
        counts.candidates = through_patch;
        let mut random = BladeRandom(
            patch.seed
                ^ (u64::from(coord[0]) << 32 | u64::from(coord[1]))
                    .wrapping_mul(0x9E37_79B9_7F4A_7C15),
        );
        for batch in blade_mesh_batches(count, include_anchors) {
            let mut positions = Vec::with_capacity(batch * 3);
            let mut normals = Vec::with_capacity(batch * 3);
            let mut anchors = include_anchors.then(|| Vec::with_capacity(batch * 3));
            for _ in 0..batch {
                let x = random.between(min[0], max[0]);
                let z = random.between(min[1], max[1]);
                // Consume the whole candidate before masking so editing the terrain does
                // not shift the sequence of subsequent roots, sizes or orientations.
                let height = random.between(patch.blade_height[0], patch.blade_height[1]);
                let angle = random.between(0.0, std::f32::consts::TAU);
                let Some(surface) = surface_at([x, z]) else {
                    continue;
                };
                if !patch.terrain_materials.is_empty()
                    && patch
                        .terrain_materials
                        .binary_search(&surface.material)
                        .is_err()
                {
                    continue;
                }
                let root = Vec3::new(x, surface.height, z).as_dvec3();
                let (sin, cos) = f64::from(angle).sin_cos();
                let half_width = DVec3::new(cos, 0.0, sin) * (0.5 * f64::from(patch.blade_width));
                let tip = root + DVec3::new(-0.16 * sin, 1.0, 0.16 * cos) * f64::from(height);
                let vertices = [root - half_width, root + half_width, tip].map(|p| p.as_vec3());
                // Measure the face after rounding to the actual GPU positions. A
                // blade too small to resolve here may collapse even with finite inputs.
                let [a, b, c] = vertices.map(|p| p.as_dvec3());
                let normal = (b - a).cross(c - a).try_normalize();
                let Some(normal) = normal.filter(|n| n.is_finite() && c.y > a.y) else {
                    counts.unrepresentable += 1;
                    continue;
                };
                positions.extend(vertices.map(|p| p.to_array()));
                normals.extend([normal.as_vec3().to_array(); 3]);
                if let Some(anchors) = &mut anchors {
                    anchors.extend([[x, z]; 3]);
                }
            }
            if positions.is_empty() {
                continue;
            }
            counts.blades += positions.len() / 3;
            counts.meshes += 1;
            let mut mesh = Mesh::new(
                PrimitiveTopology::TriangleList,
                RenderAssetUsages::default(),
            )
            .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
            .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
            if let Some(anchors) = anchors {
                mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, anchors);
            }
            let [r, g, b] = patch.color;
            publish(
                mesh,
                StandardMaterial {
                    base_color: Color::srgb(r, g, b),
                    perceptual_roughness: 0.9,
                    double_sided: true,
                    cull_mode: None,
                    ..default()
                },
            );
        }
    });
    counts
}

// SplitMix64. The upper 24 bits map exactly to a uniform f32 in [0, 1).
struct BladeRandom(u64);

impl BladeRandom {
    fn between(&mut self, min: f32, max: f32) -> f32 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let unit = ((z ^ (z >> 31)) >> 40) as f32 / (1u32 << 24) as f32;
        (f64::from(min) + (f64::from(max) - f64::from(min)) * f64::from(unit)) as f32
    }
}

#[cfg(test)]
mod tests;
