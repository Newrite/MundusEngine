//! A postprocessing shader that implements volumetric fog via raymarching and
//! sampling light shadow maps.
//!
//! The overall approach is a combination of the volumetric rendering in [1] and
//! the shadow map raymarching in [2]. First, we raytrace the AABB of the fog
//! volume in order to determine how long our ray is. Then we do a raymarch, with
//! physically-based calculations at each step to determine how much light was
//! absorbed, scattered out, and scattered in. To determine in-scattering, we
//! sample the shadow map for the light to determine whether the point was in
//! shadow or not.
//!
//! [1]: https://www.scratchapixel.com/lessons/3d-basic-rendering/volume-rendering-for-developers/intro-volume-rendering.html
//!
//! [2]: http://www.alexandre-pestana.com/volumetric-lights/

import bevy_core_pipeline::fullscreen_vertex_shader::FullscreenVertexOutput;
import package::atmosphere::{
    functions::{calculate_visible_sun_ratio, clamp_to_surface},
    bruneton_functions::transmittance_lut_r_mu_to_uv,
};
import package::render::mesh_functions::{get_world_from_local, mesh_position_local_to_clip};
import package::render::mesh_view_bindings::{
    globals, lights, view, clustered_lights,
    atmosphere, atmosphere_transmittance_texture, atmosphere_transmittance_sampler
};
import package::render::mesh_view_types::{
    DIRECTIONAL_LIGHT_FLAGS_SHADOWS_ENABLED_BIT,
    DIRECTIONAL_LIGHT_FLAGS_VOLUMETRIC_BIT,
    POINT_LIGHT_FLAGS_SHADOWS_ENABLED_BIT,
    POINT_LIGHT_FLAGS_VOLUMETRIC_BIT,
    POINT_LIGHT_FLAGS_SPOT_LIGHT_Y_NEGATIVE,
};
import package::render::shadow_sampling::{
    sample_shadow_map_hardware,
    sample_shadow_cubemap,
    sample_shadow_map,
    SPOT_SHADOW_TEXEL_SIZE
};
import package::render::shadows::{get_cascade_index, world_to_directional_light_local};
import package::render::utils::interleaved_gradient_noise;
import package::render::view_transformations::{
    direction_view_to_world,
    frag_coord_to_ndc,
    position_ndc_to_view,
    position_view_to_world,
    uv_to_ndc,
};
import bevy_render::maths::orthonormalize;
import package::render::clustered_forward as clustering;
import package::render::pbr_lighting::getDistanceAttenuation;
@if(SUN_LOCAL_SPOT)
import package::volumetric_fog::spot_scattering::{sample_spot, spot_distance_bounds, spot_shadow_slice};

/// The GPU version of [`VolumetricFog`]. See the comments in
/// `volumetric_fog/mod.rs` for descriptions of the fields here.
struct VolumetricFog {
    clip_from_local: mat4x4<f32>,
    uvw_from_world: mat4x4<f32>,
    far_planes: array<vec4<f32>, 6>,
    fog_color: vec3<f32>,
    light_tint: vec3<f32>,
    ambient_color: vec3<f32>,
    ambient_intensity: f32,
    step_count: u32,
    bounding_radius: f32,
    absorption: f32,
    scattering: f32,
    density_factor: f32,
    density_texture_offset: vec3<f32>,
    scattering_asymmetry: f32,
    light_intensity: f32,
    jitter_strength: f32,
    sun_distance: f32,
    sun_extinction: f32,
    sun_scattering_albedo: f32,
    water_plane_height: f32,
    local_spot_index: u32,
    sun_shadows: u32,
}

@group(1) @binding(0) var<uniform> volumetric_fog: VolumetricFog;

@if(MULTISAMPLED)
@group(1) @binding(1) var depth_texture: texture_depth_multisampled_2d;
@else
@group(1) @binding(1) var depth_texture: texture_depth_2d;

@if(DENSITY_TEXTURE) {
@group(1) @binding(2) var density_texture: texture_3d<f32>;
@group(1) @binding(3) var density_sampler: sampler;
}

/// 1 / (4π)
const FRAC_4_PI: f32 = 0.07957747154594767;

struct Vertex {
    @builtin(instance_index) instance_index: u32,
    @location(0) position: vec3<f32>,
}

@vertex
fn vertex(vertex: Vertex) -> @builtin(position) vec4<f32> {
    return volumetric_fog.clip_from_local * vec4<f32>(vertex.position, 1.0);
}

/// The common Henyey-Greenstein asymmetric phase function [1] [2].
///
/// This determines how much light goes toward the viewer as opposed to away from
/// the viewer. From a visual point of view, it controls how the light shafts
/// appear and disappear as the camera looks at the light source.
///
/// [1]: https://www.scratchapixel.com/lessons/3d-basic-rendering/volume-rendering-for-developers/ray-marching-get-it-right.html
///
/// [2]: https://www.pbr-book.org/4ed/Volume_Scattering/Phase_Functions#TheHenyeyndashGreensteinPhaseFunction
fn henyey_greenstein(neg_LdotV: f32) -> f32 {
    let g = volumetric_fog.scattering_asymmetry;
    let denom = 1.0 + g * g - 2.0 * g * neg_LdotV;
    return FRAC_4_PI * (1.0 - g * g) / (denom * sqrt(denom));
}

@if(SUN_ONLY)
struct SunFogIntegration {
    medium: vec4<f32>,
    @if(SUN_WATER_PREFIX)
    water: vec4<f32>,
}

@if(SUN_ONLY)
fn integrate_sun_fog(ndc_xy: vec2<f32>, depth: f32) -> SunFogIntegration {
    var result: SunFogIntegration;
    result.medium.a = 1.0;
    let required_flags = DIRECTIONAL_LIGHT_FLAGS_VOLUMETRIC_BIT | DIRECTIONAL_LIGHT_FLAGS_SHADOWS_ENABLED_BIT;
    var sun_index = lights.n_directional_lights;
    if (volumetric_fog.sun_shadows != 0u) {
        for (var index = 0u; index < lights.n_directional_lights; index += 1u) {
            let light = &lights.directional_lights[index];
            if (((*light).flags & required_flags) == required_flags && (*light).num_cascades > 0u) {
                sun_index = index;
                break;
            }
        }
    }
    let has_sun = sun_index < lights.n_directional_lights;
    @if(SUN_LOCAL_SPOT)
    let local_shadow_slice = spot_shadow_slice(volumetric_fog.local_spot_index);
    @if(SUN_LOCAL_SPOT)
    let has_spot = local_shadow_slice >= 0;
    @else
    let has_spot = false;

    let steps = volumetric_fog.step_count;
    let extinction = volumetric_fog.sun_extinction;
    if ((!has_sun && !has_spot) || steps == 0u || extinction <= 0.0) {
        return result;
    }
    let sun = &lights.directional_lights[select(0u, sun_index, has_sun)];

    let ray_view = normalize(position_ndc_to_view(vec3(ndc_xy, 1.0)));
    let ray_world = normalize(direction_view_to_world(ray_view));
    let origin = position_view_to_world(vec3(0.0));
    var ray_length = volumetric_fog.sun_distance;
    if (has_sun) {
        let last_split = (*sun).cascades[(*sun).num_cascades - 1u].far_bound;
        ray_length = min(ray_length, last_split / -ray_view.z);
    }
    @if(SUN_WATER_PREFIX)
    var opaque_distance = 3.402823e+38;
    // Cleared reverse-Z is the sky. Unproject only actual opaque depth.
    if (depth > 0.0) {
        let position_view = position_ndc_to_view(vec3(ndc_xy, depth));
        ray_length = min(ray_length, position_view.z / ray_view.z);
        @if(SUN_WATER_PREFIX)
        opaque_distance = position_view.z / ray_view.z;
    }
    if (ray_length <= 0.0) {
        return result;
    }

    @if(SUN_WATER_PREFIX)
    var water_length = -1.0;
    @if(SUN_WATER_PREFIX)
    if (abs(ray_world.y) > 1e-6) {
        let water_distance = (volumetric_fog.water_plane_height - origin.y) / ray_world.y;
        if (water_distance > 0.0 && water_distance <= opaque_distance) {
            water_length = min(water_distance, ray_length);
        }
    }

    @if(SUN_LOCAL_SPOT)
    var spot_bounds = vec2(1.0, -1.0);
    @if(SUN_LOCAL_SPOT)
    if (has_spot) {
        spot_bounds = spot_distance_bounds(volumetric_fog.local_spot_index, origin, ray_world, ray_length);
        if (!has_sun && (spot_bounds.y < 0.0 || spot_bounds.x > ray_length)) {
            result.medium.a = exp(-extinction * ray_length);
            @if(SUN_WATER_PREFIX)
            if (water_length >= 0.0) {
                result.water.a = 1.0 + exp(-extinction * water_length);
            }
            return result;
        }
    }

    let step_length = ray_length / f32(steps);
    let optical_depth = extinction * step_length;
    let step_transmittance = exp(-optical_depth);
    // Integrate Beer transmittance analytically over a homogeneous segment.
    // The thin-segment limit avoids cancellation when exp(-x) rounds to 1.
    let step_opacity = select(1.0 - step_transmittance, optical_depth * (1.0 - 0.5 * optical_depth), optical_depth < 0.001);
    var L = vec3(0.0);
    var depth_offset = vec3(0.0);
    var sun_radiance = vec3(0.0);
    var cascade_far = 0.0;
    if (has_sun) {
        L = (*sun).direction_to_light.xyz;
        let phase = henyey_greenstein(dot(L, ray_world));
        depth_offset = (*sun).shadow_depth_bias * L;
        sun_radiance = (*sun).color.rgb * (view.exposure * phase * volumetric_fog.sun_scattering_albedo * step_opacity);
        cascade_far = (*sun).cascades[0u].far_bound;
    }
    var radiance = vec3(0.0);
    var transmittance = 1.0;
    var cascade = 0u;

    for (var step = 0u; step < steps; step += 1u) {
        var in_scattering = vec3(0.0);
        let distance = (f32(step) + 0.5) * step_length;
        let view_depth = -(distance * ray_view.z);
        let point_world = origin + ray_world * distance;
        // Midpoints are ordered by view depth. Keep the current split and only
        // read a new bound when a sample crosses it.
        while (has_sun && view_depth >= cascade_far && cascade + 1u < (*sun).num_cascades) {
            cascade += 1u;
            cascade_far = (*sun).cascades[cascade].far_bound;
        }
        if (has_sun && view_depth < cascade_far) {
            let light_local = world_to_directional_light_local(sun_index, cascade, vec4(point_world + depth_offset, 1.0));
            // Unknown coverage contributes no direct scattering.
            if (light_local.w != 0.0) {
                let layer = i32((*sun).depth_texture_base_index + cascade);
                let visibility = sample_shadow_map_hardware(light_local.xy, light_local.z, layer);
                if (visibility > 0.0) {
                    var incident = sun_radiance;
                    @if(ATMOSPHERE) {
                        let P_as = (atmosphere.world_to_atmosphere * vec4(point_world, 1.0)).xyz;
                        let P_clamped = clamp_to_surface(atmosphere, P_as);
                        let radius = length(P_clamped);
                        let mu_light = dot(L, normalize(P_clamped));
                        incident *= sample_transmittance_lut(radius, mu_light) *
                            calculate_visible_sun_ratio(atmosphere, radius, mu_light, (*sun).sun_disk_angular_size);
                    }
                    in_scattering = incident * (transmittance * visibility);
                }
            }
        }
        @if(SUN_LOCAL_SPOT)
        if (distance >= spot_bounds.x && distance <= spot_bounds.y) {
            let spot = sample_spot(volumetric_fog.local_spot_index, local_shadow_slice, point_world);
            let phase = henyey_greenstein(dot(spot.direction, ray_world));
            in_scattering += spot.radiance *
                (view.exposure * phase * volumetric_fog.sun_scattering_albedo * step_opacity * transmittance);
        }
        @if(SUN_WATER_PREFIX)
        if (water_length >= 0.0 && result.water.a == 0.0 && water_length <= f32(step + 1u) * step_length) {
            // Use this segment's visibility for its partial integral, with
            // exactly the same Beer law as the opaque endpoint.
            let partial_depth = extinction * clamp(water_length - f32(step) * step_length, 0.0, step_length);
            let partial_opacity = select(1.0 - exp(-partial_depth), partial_depth * (1.0 - 0.5 * partial_depth), partial_depth < 0.001);
            let ratio = partial_opacity / max(step_opacity, 1e-30);
            result.water = vec4(radiance + ratio * in_scattering, 1.0 + exp(-extinction * water_length));
        }
        radiance += in_scattering;
        transmittance *= step_transmittance;
        if (transmittance < 0.001) {
            break;
        }
    }
    @if(SUN_WATER_PREFIX)
    if (water_length >= 0.0 && result.water.a == 0.0) {
        result.water = vec4(radiance, 1.0 + exp(-extinction * water_length));
    }
    result.medium = vec4(radiance, exp(-extinction * ray_length));
    return result;
}

@if(SUN_ONLY && !SUN_REDUCED_RESOLUTION)
@fragment
fn sun_fog_fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let depth = textureLoad(depth_texture, vec2<i32>(position.xy), 0);
    let fog = integrate_sun_fog(frag_coord_to_ndc(position).xy, depth).medium;
    return vec4(fog.rgb, 1.0 - fog.a);
}

@if(SUN_REDUCED_RESOLUTION)
struct SunFogReducedResolution {
    @location(0) medium: vec4<f32>,
    @location(1) near_depth: f32,
    @if(SUN_WATER_PREFIX)
    @location(2) water_prefix: vec4<f32>,
}

@if(SUN_REDUCED_RESOLUTION)
@fragment
fn sun_fog_reduced_fragment(@builtin(position) position: vec4<f32>) -> SunFogReducedResolution {
    let viewport = view.main_pass_viewport;
    @if(SUN_QUARTER_RESOLUTION)
    let tile_width = 4;
    @else
    let tile_width = 2;
    let tile_origin = vec2<i32>(position.xy) * tile_width;
    let last_pixel = vec2<i32>(viewport.zw) - vec2(1);
    let depth_origin = vec2<i32>(viewport.xy);
    var near_depth = 0.0;
    var ray_sample = min(vec2<f32>(tile_origin) + vec2(0.5 * f32(tile_width)), viewport.zw - vec2(0.5));

    // Take the maximum because the main depth uses reverse-Z. Short or odd
    // border tiles only read pixels inside the actual main-pass viewport.
    for (var y = 0; y < tile_width; y += 1) {
        for (var x = 0; x < tile_width; x += 1) {
            let pixel = tile_origin + vec2(x, y);
            if (all(pixel <= last_pixel)) {
                let depth = textureLoad(depth_texture, depth_origin + pixel, 0);
                if (depth > near_depth) {
                    near_depth = depth;
                    ray_sample = vec2<f32>(pixel) + vec2(0.5);
                }
            }
        }
    }
    let ndc = uv_to_ndc(ray_sample / viewport.zw);
    let fog = integrate_sun_fog(ndc, near_depth);
    @if(SUN_WATER_PREFIX)
    return SunFogReducedResolution(fog.medium, near_depth, fog.water);
    @else
    return SunFogReducedResolution(fog.medium, near_depth);
}

@if(!SUN_ONLY)
@fragment
fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    // Unpack the `volumetric_fog` settings.
    let uvw_from_world = volumetric_fog.uvw_from_world;
    let fog_color = volumetric_fog.fog_color;
    let ambient_color = volumetric_fog.ambient_color;
    let ambient_intensity = volumetric_fog.ambient_intensity;
    let step_count = volumetric_fog.step_count;
    let bounding_radius = volumetric_fog.bounding_radius;
    let absorption = volumetric_fog.absorption;
    let scattering = volumetric_fog.scattering;
    let density_factor = volumetric_fog.density_factor;
    let density_texture_offset = volumetric_fog.density_texture_offset;
    let light_tint = volumetric_fog.light_tint;
    let light_intensity = volumetric_fog.light_intensity;
    let jitter_strength = volumetric_fog.jitter_strength;

    // Unpack the view.
    let exposure = view.exposure;

    // Sample the depth to put an upper bound on the length of the ray (as we
    // shouldn't trace through solid objects). If this is multisample, just use
    // sample 0; this is approximate but good enough.
    let frag_coord = position;
    let ndc_end_depth_from_buffer = textureLoad(depth_texture, vec2<i32>(frag_coord.xy), 0);
    let view_end_depth_from_buffer = -position_ndc_to_view(
        frag_coord_to_ndc(vec4(position.xy, ndc_end_depth_from_buffer, 1.0))).z;

    // Build the view ray from the near plane so this works for orthographic
    // projections too, then clip it against the six face planes.
    let ndc_xy = frag_coord_to_ndc(frag_coord).xy;
    let Ro_view = position_ndc_to_view(vec3(ndc_xy, 1.0));
    let Rd_view = normalize(position_ndc_to_view(vec3(ndc_xy, 0.5)) - Ro_view);

    var t_enter = 0.0;
    var t_exit = 3.402823e+38;
    var misses = false;
    for (var plane_index = 0; plane_index < 6; plane_index += 1) {
        let plane = volumetric_fog.far_planes[plane_index];
        let dist = dot(plane.xyz, Ro_view) + plane.w;
        let denom = dot(plane.xyz, Rd_view);
        if (abs(denom) < 1e-9) {
            if (dist < 0.0) {
                misses = true;
            }
            continue;
        }
        let t = -dist / denom;
        if (denom > 0.0) {
            t_enter = max(t_enter, t);
        } else {
            t_exit = min(t_exit, t);
        }
    }

    if (misses || t_exit <= t_enter) {
        return vec4(0.0, 0.0, 0.0, 0.0);
    }

    let start_pos_view = Ro_view + Rd_view * t_enter;

    // We assume world and view have the same scale here.
    let start_depth_view = -start_pos_view.z;
    let end_depth_view = min(-(Ro_view + Rd_view * t_exit).z, view_end_depth_from_buffer);

    let ray_length_view = max(0.0, end_depth_view - start_depth_view);
    // If the end is behind the start of the first opaque pixel, then we know it
    // is occluded, and we don't need to render it
    if (ray_length_view == 0.0) {
        return vec4(0.0, 0.0, 0.0, 0.0);
    }
    let inv_step_count = 1.0 / f32(step_count);
    let step_size_world = ray_length_view * inv_step_count;

    let directional_light_count = lights.n_directional_lights;

    // Calculate the ray origin (`Ro`) and the ray direction (`Rd`) in world
    // coordinates.
    var Ro_world = position_view_to_world(start_pos_view);
    let Rd_world = normalize(direction_view_to_world(Rd_view));

    // Offset by jitter.
    let jitter = interleaved_gradient_noise(position.xy, globals.frame_count) * jitter_strength;
    Ro_world += Rd_world * jitter;

    // Use Beer's law [1] [2] to calculate the maximum amount of light that each
    // directional light could contribute, and modulate that value by the light
    // tint and fog color. (The actual value will in turn be modulated by the
    // phase according to the Henyey-Greenstein formula.)
    //
    // [1]: https://www.scratchapixel.com/lessons/3d-basic-rendering/volume-rendering-for-developers/intro-volume-rendering.html
    //
    // [2]: https://en.wikipedia.org/wiki/Beer%E2%80%93Lambert_law

    // Use Beer's law again to accumulate the ambient light all along the path.
    var accumulated_color = exp(-ray_length_view * (absorption + scattering)) * ambient_color *
        ambient_intensity;

    // This is the amount of the background that shows through. We're actually
    // going to recompute this over and over again for each directional light,
    // coming up with the same values each time.
    var background_alpha = 1.0;

    // If we have a density texture, transform to its local space.
    @if(DENSITY_TEXTURE)
    let Ro_uvw = (uvw_from_world * vec4(Ro_world, 1.0)).xyz;
    @if(DENSITY_TEXTURE)
    let Rd_step_uvw = mat3x3(uvw_from_world[0].xyz, uvw_from_world[1].xyz, uvw_from_world[2].xyz) *
        (Rd_world * step_size_world);

    for (var light_index = 0u; light_index < directional_light_count; light_index += 1u) {
        let light = &lights.directional_lights[light_index];
        let required_flags = DIRECTIONAL_LIGHT_FLAGS_VOLUMETRIC_BIT | DIRECTIONAL_LIGHT_FLAGS_SHADOWS_ENABLED_BIT;
        if (((*light).flags & required_flags) != required_flags || (*light).num_cascades == 0u) {
            continue;
        }

        let L = (*light).direction_to_light.xyz;

        // Offset the depth value by the bias.
        let depth_offset = (*light).shadow_depth_bias * L;

        // Compute phase, which determines the fraction of light that's
        // scattered toward the camera instead of away from it.
        let neg_LdotV = dot(normalize(L), Rd_world);
        let phase = henyey_greenstein(neg_LdotV);

        // Reset `background_alpha` for a new raymarch.
        background_alpha = 1.0;

        // Start raymarching.
        for (var step = 0u; step < step_count; step += 1u) {
            // As an optimization, break if we've gotten too dark.
            if (background_alpha < 0.001) {
                break;
            }

            // Calculate where we are in the ray.
            let P_world = Ro_world + Rd_world * f32(step) * step_size_world;
            let P_view = start_pos_view + Rd_view * f32(step) * step_size_world;

            var density = density_factor;
            // Take the density texture into account, if there is one.
            //
            // The uvs should never go outside the (0, 0, 0) to (1, 1, 1) box,
            // but sometimes due to floating point error they can. Handle this
            // case.
            @if(DENSITY_TEXTURE)
            let P_uvw = Ro_uvw + Rd_step_uvw * f32(step);
            @if(DENSITY_TEXTURE)
            if (all(P_uvw >= vec3(0.0)) && all(P_uvw <= vec3(1.0))) {
                density *= textureSampleLevel(density_texture, density_sampler, P_uvw + density_texture_offset, 0.0).r;
            } else {
                density = 0.0;
            }

            // Calculate absorption (amount of light absorbed by the fog) and
            // out-scattering (amount of light the fog scattered away).
            let sample_attenuation = exp(-step_size_world * density * (absorption + scattering));

            // Process absorption and out-scattering.
            background_alpha *= sample_attenuation;

            // Compute in-scattering (amount of light other fog particles
            // scattered into this ray). This is where any directional light is
            // scattered in.

            // Prepare to sample the shadow map.
            let cascade_index = get_cascade_index(light_index, P_view.z);
            if (cascade_index >= (*light).num_cascades) {
                continue;
            }
            let light_local = world_to_directional_light_local(
                light_index,
                cascade_index,
                vec4(P_world + depth_offset, 1.0)
            );

            // If we're outside the shadow map entirely, local light attenuation
            // is zero.
            var local_light_attenuation = f32(light_local.w != 0.0);

            // Otherwise, sample the shadow map to determine whether, and by how
            // much, this sample is in the light.
            if (local_light_attenuation != 0.0) {
                let cascade = &(*light).cascades[cascade_index];
                let array_index = i32((*light).depth_texture_base_index + cascade_index);
                local_light_attenuation =
                    sample_shadow_map_hardware(light_local.xy, light_local.z, array_index);
            }

            if (local_light_attenuation != 0.0) {
                let light_attenuation = exp(-density * bounding_radius * (absorption + scattering));
                var light_factors_per_step = fog_color * light_tint * light_attenuation *
                    scattering * density * step_size_world * light_intensity * exposure;

@if(ATMOSPHERE) {
                // attenuate by atmospheric scattering
                let P = P_world + depth_offset;
                let P_as = (atmosphere.world_to_atmosphere * vec4(P, 1.0)).xyz;
                let P_clamped = clamp_to_surface(atmosphere, P_as);
                let r = length(P_clamped);
                let local_up = normalize(P_clamped);
                let mu_light = dot(L, local_up);

                let transmittance = sample_transmittance_lut(r, mu_light);
                let sun_visibility = calculate_visible_sun_ratio(atmosphere, r, mu_light, (*light).sun_disk_angular_size);
                light_factors_per_step *= transmittance * sun_visibility;
}

                // Modulate the factor we calculated above by the phase, fog color,
                // light color, light tint.
                let light_color_per_step = (*light).color.rgb * phase * light_factors_per_step;

                // Accumulate the light.
                accumulated_color += light_color_per_step * local_light_attenuation *
                    background_alpha;
            }
        }
    }

    // Point lights and Spot lights
    let is_orthographic = view.clip_from_view[3].w == 1.0;

    // Reset `background_alpha` for a new raymarch.
    background_alpha = 1.0;

    // Start raymarching.
    for (var step = 0u; step < step_count; step += 1u) {
        // As an optimization, break if we've gotten too dark.
        if (background_alpha < 0.001) {
            break;
        }

        // Calculate where we are in the ray.
        let P_world = Ro_world + Rd_world * f32(step) * step_size_world;
        let P_view = start_pos_view + Rd_view * f32(step) * step_size_world;

        var density = density_factor;
            // Take the density texture into account, if there is one.
            //
            // The uvs should never go outside the (0, 0, 0) to (1, 1, 1) box,
            // but sometimes due to floating point error they can. Handle this
            // case.
            @if(DENSITY_TEXTURE)
            let P_uvw = Ro_uvw + Rd_step_uvw * f32(step);
            @if(DENSITY_TEXTURE)
            if (all(P_uvw >= vec3(0.0)) && all(P_uvw <= vec3(1.0))) {
                density *= textureSampleLevel(density_texture, density_sampler, P_uvw + density_texture_offset, 0.0).r;
            } else {
                density = 0.0;
            }

        var sample_color = vec3(0.0);

        let cluster_index = clustering::view_fragment_cluster_index(frag_coord.xy, P_view.z, is_orthographic);
        var clusterable_object_index_ranges = clustering::unpack_clusterable_object_index_ranges(cluster_index);
        for (var i: u32 = clusterable_object_index_ranges.first_point_light_index_offset;
            i < clusterable_object_index_ranges.first_rect_light_index_offset;
            i = i + 1u)
        {
            let light_id = clustering::get_clusterable_object_id(i);
            let light = &clustered_lights.data[light_id];
            if (((*light).flags & POINT_LIGHT_FLAGS_VOLUMETRIC_BIT) == 0) {
                continue;
            }

            let light_to_frag = (*light).position_radius.xyz - P_world;
            let V = Rd_world;
            let L = normalize(light_to_frag);
            let distance_square = dot(light_to_frag, light_to_frag);
            let distance_atten = getDistanceAttenuation(distance_square, (*light).color_inverse_square_range.w);
            var local_light_attenuation = distance_atten;
            if (i < clusterable_object_index_ranges.first_spot_light_index_offset) {
                var shadow: f32 = 1.0;
                if (((*light).flags & POINT_LIGHT_FLAGS_SHADOWS_ENABLED_BIT) != 0u) {
                    shadow = fetch_point_shadow_without_normal(light_id, vec4(P_world, 1.0), position.xy);
                }
                local_light_attenuation *= shadow;
            } else {
                // spot light attenuation
                // reconstruct spot dir from x/z and y-direction flag
                var spot_dir = vec3<f32>((*light).light_custom_data.x, 0.0, (*light).light_custom_data.y);
                spot_dir.y = sqrt(max(0.0, 1.0 - spot_dir.x * spot_dir.x - spot_dir.z * spot_dir.z));
                if ((*light).flags & POINT_LIGHT_FLAGS_SPOT_LIGHT_Y_NEGATIVE) != 0u {
                    spot_dir.y = -spot_dir.y;
                }

                // calculate attenuation based on filament formula https://google.github.io/filament/Filament.md.html#listing_glslpunctuallight
                // spot_scale and spot_offset have been precomputed
                // note we normalize here to get "l" from the filament listing. spot_dir is already normalized
                let cd = dot(-spot_dir, normalize(light_to_frag));
                let attenuation = saturate(cd * (*light).light_custom_data.z + (*light).light_custom_data.w);
                let spot_attenuation = attenuation * attenuation;

                var shadow: f32 = 1.0;
                if (((*light).flags & POINT_LIGHT_FLAGS_SHADOWS_ENABLED_BIT) != 0u) {
                    shadow = fetch_spot_shadow_without_normal(light_id, vec4(P_world, 1.0), position.xy);
                }
                local_light_attenuation *= spot_attenuation * shadow;
            }

            let light_attenuation = exp(-density * bounding_radius * (absorption + scattering));
            let light_factors_per_step = fog_color * light_tint * light_attenuation *
                scattering * density * step_size_world * light_intensity * exposure;

            // Modulate the factor we calculated above by the phase, fog color,
            // light color, light tint.
            let light_color_per_step = (*light).color_inverse_square_range.rgb * light_factors_per_step;

            // Accumulate the light.
            sample_color += light_color_per_step * local_light_attenuation;
        }

        // Calculate absorption (amount of light absorbed by the fog) and
        // out-scattering (amount of light the fog scattered away).
        let sample_attenuation = exp(-step_size_world * density * (absorption + scattering));

        // Process absorption and out-scattering.
        background_alpha *= sample_attenuation;
        accumulated_color += sample_color * background_alpha;
    }

    // We're done! Return the color with alpha so it can be blended onto the
    // render target.
    return vec4(accumulated_color, 1.0 - background_alpha);
}

@if(!SUN_ONLY)
fn fetch_point_shadow_without_normal(light_id: u32, frag_position: vec4<f32>, frag_coord_xy: vec2<f32>) -> f32 {
    let light = &clustered_lights.data[light_id];

    // because the shadow maps align with the axes and the frustum planes are at 45 degrees
    // we can get the worldspace depth by taking the largest absolute axis
    let surface_to_light = (*light).position_radius.xyz - frag_position.xyz;
    let surface_to_light_abs = abs(surface_to_light);
    let distance_to_light = max(surface_to_light_abs.x, max(surface_to_light_abs.y, surface_to_light_abs.z));

    // The normal bias here is already scaled by the texel size at 1 world unit from the light.
    // The texel size increases proportionally with distance from the light so multiplying by
    // distance to light scales the normal bias to the texel size at the fragment distance.
    let depth_offset = (*light).shadow_depth_bias * normalize(surface_to_light.xyz);
    let offset_position = frag_position.xyz + depth_offset;

    // similar largest-absolute-axis trick as above, but now with the offset fragment position
    let frag_ls = offset_position.xyz - (*light).position_radius.xyz;
    let abs_position_ls = abs(frag_ls);
    let major_axis_magnitude = max(abs_position_ls.x, max(abs_position_ls.y, abs_position_ls.z));

    // NOTE: These simplifications come from multiplying:
    // projection * vec4(0, 0, -major_axis_magnitude, 1.0)
    // and keeping only the terms that have any impact on the depth.
    // Projection-agnostic approach:
    let zw = -major_axis_magnitude * (*light).light_custom_data.xy + (*light).light_custom_data.zw;
    let depth = zw.x / zw.y;

    // Do the lookup, using HW PCF and comparison. Cubemaps assume a left-handed coordinate space,
    // so we have to flip the z-axis when sampling.
    let flip_z = vec3(1.0, 1.0, -1.0);
    return sample_shadow_cubemap(frag_ls * flip_z, distance_to_light, depth, light_id, frag_coord_xy);
}

@if(!SUN_ONLY)
fn fetch_spot_shadow_without_normal(light_id: u32, frag_position: vec4<f32>, frag_coord_xy: vec2<f32>) -> f32 {
    let light = &clustered_lights.data[light_id];

    let surface_to_light = (*light).position_radius.xyz - frag_position.xyz;

    // construct the light view matrix
    var spot_dir = vec3<f32>((*light).light_custom_data.x, 0.0, (*light).light_custom_data.y);
    // reconstruct spot dir from x/z and y-direction flag
    spot_dir.y = sqrt(max(0.0, 1.0 - spot_dir.x * spot_dir.x - spot_dir.z * spot_dir.z));
    if (((*light).flags & POINT_LIGHT_FLAGS_SPOT_LIGHT_Y_NEGATIVE) != 0u) {
        spot_dir.y = -spot_dir.y;
    }

    // view matrix z_axis is the reverse of transform.forward()
    let fwd = -spot_dir;
    let offset_position =
        -surface_to_light
        + ((*light).shadow_depth_bias * normalize(surface_to_light));

    let light_inv_rot = orthonormalize(fwd);

    // because the matrix is a pure rotation matrix, the inverse is just the transpose, and to calculate
    // the product of the transpose with a vector we can just post-multiply instead of pre-multiplying.
    // this allows us to keep the matrix construction code identical between CPU and GPU.
    let projected_position = offset_position * light_inv_rot;

    // divide xy by perspective matrix "f" and by -projected.z (projected.z is -projection matrix's w)
    // to get ndc coordinates
    let f_div_minus_z = 1.0 / ((*light).spot_light_tan_angle * -projected_position.z);
    let shadow_xy_ndc = projected_position.xy * f_div_minus_z;
    // convert to uv coordinates
    let shadow_uv = shadow_xy_ndc * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5, 0.5);

    // 0.1 must match POINT_LIGHT_NEAR_Z
    let depth = 0.1 / -projected_position.z;

    return sample_shadow_map(
        shadow_uv,
        depth,
        i32(light_id) + lights.spot_light_shadowmap_offset,
        frag_coord_xy,
        SPOT_SHADOW_TEXEL_SIZE
    );
}

@if(ATMOSPHERE)
fn sample_transmittance_lut(r: f32, mu: f32) -> vec3<f32> {
    let uv = transmittance_lut_r_mu_to_uv(atmosphere, r, mu);
    return textureSampleLevel(
        atmosphere_transmittance_texture,
        atmosphere_transmittance_sampler, uv, 0.0).rgb;
}
