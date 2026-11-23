//! Visibility Bitmask Ambient Occlusion (VBAO)
//! Paper: https://arxiv.org/html/2301.11376v2
//!
//! Source code heavily based on XeGTAO v1.30 from Intel
//! https://github.com/GameTechDev/XeGTAO/blob/0d177ce06bfa642f64d8af4de1197ad1bcb862d4/Source/Rendering/Shaders/XeGTAO.hlsli
//!
//! Source code based on the existing XeGTAO implementation and
//! https://cdrinmatane.github.io/posts/ssaovb-code/
//!
//! Source code base on SSRT3 implementation
//! https://github.com/cdrinmatane/SSRT3

import bevy_render::maths::fast_acos;

import bevy_render::{
    view::View,
    globals::Globals,
    maths::{PI, HALF_PI},
};
@if(HALF_RESOLUTION)
import package::ssao::utils::{half_ao_sample_offset, pack_half_ao_sample};
@if(AO_DEPTH_NORMALS)
import package::ssao::geometry_normals::geometric_normal;

@group(0) @binding(0) var preprocessed_depth: texture_2d<f32>;
@if(AO_DEPTH_NORMALS)
@group(0) @binding(1) var geometric_depth: texture_depth_2d;
@else
@group(0) @binding(1) var normals: texture_2d<f32>;
@group(0) @binding(2) var hilbert_index_lut: texture_2d<u32>;
@if(HALF_RESOLUTION)
@group(0) @binding(3) var half_ao_samples: texture_storage_2d<rg32uint, write>;
@elif(USE_R16FLOAT)
@group(0) @binding(3) var ambient_occlusion: texture_storage_2d<r16float, write>;
@else
@group(0) @binding(3) var ambient_occlusion: texture_storage_2d<r32float, write>;
@if(!HALF_RESOLUTION)
@group(0) @binding(4) var depth_differences: texture_storage_2d<r32uint, write>;
@group(0) @binding(5) var<uniform> globals: Globals;
struct SsaoSettings {
    radius: f32,
    thickness: f32,
}
@group(0) @binding(6) var<uniform> settings: SsaoSettings;
@group(1) @binding(0) var point_clamp_sampler: sampler;
@group(1) @binding(1) var linear_clamp_sampler: sampler;
@group(1) @binding(2) var<uniform> view: View;

// Independent of the number of radial depth samples. Coarse radial presets
// should change sampling density without turning one sector into 25% occlusion.
const SECTOR_COUNT: f32 = 32.0;

fn load_noise(pixel_coordinates: vec2<i32>) -> vec2<f32> {
    var index = textureLoad(hilbert_index_lut, pixel_coordinates % 64, 0).r;

@if(TEMPORAL_JITTER)
    index += 288u * (globals.frame_count % 64u);

    // R2 sequence - http://extremelearning.com.au/unreasonable-effectiveness-of-quasirandom-sequences
    return fract(0.5 + f32(index) * vec2<f32>(0.75487766624669276005, 0.5698402909980532659114));
}

@if(HALF_RESOLUTION)
fn closest_half_sample(tile: vec2<i32>) -> u32 {
    // A thin foreground pixel may occupy only one corner of this tile.
    // Reversed depth selects that pixel rather than averaging across the edge.
    let uv = vec2<f32>(tile * 2 + 1) / view.viewport.zw;
    let depths = textureGather(0, preprocessed_depth, point_clamp_sampler, uv).wzxy;
    var offset = 0u;
    for (var index = 1u; index < 4u; index += 1u) {
        if depths[index] > depths[offset] {
            offset = index;
        }
    }
    return offset;
}

/// Calculate differences in depth between neighbor pixels (later used by the spatial denoiser pass to preserve object edges)
@if(!HALF_RESOLUTION)
fn calculate_neighboring_depth_differences(pixel_coordinates: vec2<i32>) -> f32 {
    // Sample the pixel's depth and 4 depths around it
    let uv = vec2<f32>(pixel_coordinates) / view.viewport.zw;
    let depths_upper_left = textureGather(0, preprocessed_depth, point_clamp_sampler, uv);
    let depths_bottom_right = textureGather(0, preprocessed_depth, point_clamp_sampler, uv, vec2<i32>(1i, 1i));
    let depth_center = depths_upper_left.y;
    let depth_left = depths_upper_left.x;
    let depth_top = depths_upper_left.z;
    let depth_bottom = depths_bottom_right.x;
    let depth_right = depths_bottom_right.z;

    // Calculate the depth differences (large differences represent object edges)
    var edge_info = vec4<f32>(depth_left, depth_right, depth_top, depth_bottom) - depth_center;
    let slope_left_right = (edge_info.y - edge_info.x) * 0.5;
    let slope_top_bottom = (edge_info.w - edge_info.z) * 0.5;
    let edge_info_slope_adjusted = edge_info + vec4<f32>(slope_left_right, -slope_left_right, slope_top_bottom, -slope_top_bottom);
    edge_info = min(abs(edge_info), abs(edge_info_slope_adjusted));
    let bias = 0.25; // Using the bias and then saturating nudges the values a bit
    let scale = depth_center * 0.011; // Weight the edges by their distance from the camera
    edge_info = saturate((1.0 + bias) - edge_info / scale); // Apply the bias and scale, and invert edge_info so that small values become large, and vice versa

    // Pack the edge info into the texture
    let edge_info_packed = vec4<u32>(pack4x8unorm(edge_info), 0u, 0u, 0u);
    textureStore(depth_differences, pixel_coordinates, edge_info_packed);

    return depth_center;
}

fn normal_to_view_space(encoded_normal: vec3<f32>) -> vec3<f32> {
    let world_normal = (encoded_normal * 2.0) - 1.0;
    let view_from_world = mat3x3<f32>(
        view.view_from_world[0].xyz,
        view.view_from_world[1].xyz,
        view.view_from_world[2].xyz,
    );
    return view_from_world * world_normal;
}

fn reconstruct_view_space_position(depth: f32, uv: vec2<f32>) -> vec3<f32> {
    let clip_xy = vec2<f32>(uv.x * 2.0 - 1.0, 1.0 - 2.0 * uv.y);
    let t = view.view_from_clip * vec4<f32>(clip_xy, depth, 1.0);
    let view_xyz = t.xyz / t.w;
    return view_xyz;
}

fn load_and_reconstruct_view_space_position(uv: vec2<f32>, sample_mip_level: f32) -> vec3<f32> {
    let depth = textureSampleLevel(preprocessed_depth, linear_clamp_sampler, uv, sample_mip_level).r;
    return reconstruct_view_space_position(depth, uv);
}

fn update_sectors(
    min_horizon: f32,
    max_horizon: f32,
    bitmask: u32,
) -> u32 {
    // Mark sector centers in [min, max). A tiny horizon error at the edge
    // of the receiver plane must not fill the adjacent angular sector.
    let start = u32(max(0.0, ceil(min_horizon * SECTOR_COUNT - 0.5)));
    let end = u32(max(0.0, ceil(max_horizon * SECTOR_COUNT - 0.5)));
    return insertBits(bitmask, 0xFFFFFFFFu, start, max(start, end) - start);
}

fn processSample(
    delta_position: vec3<f32>,
    view_vec: vec3<f32>,
    sampling_direction: f32,
    n: vec2<f32>,
    bitmask: ptr<function, u32>,
) {
    let delta_position_back_face = delta_position - view_vec * settings.thickness;

    var front_back_horizon = vec2(
        fast_acos(clamp(dot(normalize(delta_position), view_vec), -1.0, 1.0)),
        fast_acos(clamp(dot(normalize(delta_position_back_face), view_vec), -1.0, 1.0)),
    );

    front_back_horizon = saturate(fma(vec2(sampling_direction), -front_back_horizon * (1.0 / PI), n));
    front_back_horizon = select(front_back_horizon.xy, front_back_horizon.yx, sampling_direction >= 0.0);

    *bitmask = update_sectors(front_back_horizon.x, front_back_horizon.y, *bitmask);
}

@compute
@workgroup_size(8, 8, 1)
fn ssao(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let slice_count = f32(constants::SLICE_COUNT);
    let samples_per_slice_side = f32(constants::SAMPLES_PER_SLICE_SIDE);

    @if(HALF_RESOLUTION)
    if any(global_id.xy >= textureDimensions(half_ao_samples)) {
        return;
    }
    @if(HALF_RESOLUTION)
    let sample_offset = closest_half_sample(vec2<i32>(global_id.xy));
    @if(HALF_RESOLUTION)
    let pixel_coordinates = min(
        vec2<i32>(global_id.xy * 2u) + half_ao_sample_offset(sample_offset),
        vec2<i32>(view.viewport.zw) - 1,
    );
    @else
    let pixel_coordinates = vec2<i32>(global_id.xy);
    let uv = (vec2<f32>(pixel_coordinates) + 0.5) / view.viewport.zw;

    @if(HALF_RESOLUTION)
    let pixel_depth = textureLoad(preprocessed_depth, pixel_coordinates, 0).r;
    @else
    let pixel_depth = calculate_neighboring_depth_differences(pixel_coordinates);
    @if(HALF_RESOLUTION)
    if pixel_depth == 0.0 {
        textureStore(half_ao_samples, vec2<i32>(global_id.xy), vec4<u32>(0u, 255u, 0u, 0u));
        return;
    }

    // Add the existing small offset to avoid depth precision issues.
    let pixel_position = reconstruct_view_space_position(pixel_depth + 0.00001, uv);
    @if(AO_DEPTH_NORMALS)
    let encoded_normal = geometric_normal(geometric_depth, point_clamp_sampler, pixel_coordinates, view);
    @elif(HALF_RESOLUTION)
    let encoded_normal = textureLoad(normals, pixel_coordinates + vec2<i32>(view.viewport.xy), 0).xyz;
    @if(!HALF_RESOLUTION)
    let normals_size = vec2<f32>(textureDimensions(normals));
    @if(!HALF_RESOLUTION)
    let uv_normals = (vec2<f32>(pixel_coordinates) + 0.5 + view.viewport.xy) / normals_size;
    @if(!HALF_RESOLUTION)
    let encoded_normal = textureSampleLevel(normals, point_clamp_sampler, uv_normals, 0.0).xyz;
    let pixel_normal = normal_to_view_space(encoded_normal);
    let view_vec = normalize(-pixel_position);

    let noise = load_noise(pixel_coordinates);
    let safe_radius = max(settings.radius, 0.0001);
    // Each slice direction lies in view space. Project both components with
    // their own screen scale so a UV step stays in that slice on wide views.
    let projection_scale = vec2(view.clip_from_view[0][0], view.clip_from_view[1][1]);
    let sample_scale = (-0.5 * safe_radius / pixel_position.z) * projection_scale;

    var occluded_sample_count = 0u;
    for (var slice_t = 0.0; slice_t < slice_count; slice_t += 1.0) {
        let slice = slice_t + noise.x;
        let phi = (PI / slice_count) * slice;
        let omega = vec2<f32>(cos(phi), sin(phi));

        let direction = vec3<f32>(omega.xy, 0.0);
        // Project onto an orthonormal slice basis so the normal angle is
        // independent of how far the pixel is from the view center.
        let tangent = normalize(direction - dot(direction, view_vec) * view_vec);
        let projected_normal = vec2(dot(pixel_normal, view_vec), dot(pixel_normal, tangent));
        let cos_norm = saturate(projected_normal.x / max(length(projected_normal), 0.000001));
        let n = vec2((HALF_PI - sign(projected_normal.y) * fast_acos(cos_norm)) * (1.0 / PI));

        var bitmask = 0u;

        let sample_mul = vec2<f32>(omega.x, -omega.y) * sample_scale;
        for (var sample_t = 0.0; sample_t < samples_per_slice_side; sample_t += 1.0) {
            var sample_noise = (slice_t + sample_t * samples_per_slice_side) * 0.6180339887498948482;
            sample_noise = fract(noise.y + sample_noise);

            var s = (sample_t + sample_noise) / samples_per_slice_side;
            s *= s; // https://github.com/GameTechDev/XeGTAO#sample-distribution
            let sample = s * sample_mul;

            // * view.viewport.zw gets us from [0, 1] to [0, viewport_size], which is needed for this to get the correct mip levels
            let sample_mip_level = clamp(log2(length(sample * view.viewport.zw)) - 3.3, 0.0, 5.0); // https://github.com/GameTechDev/XeGTAO#memory-bandwidth-bottleneck
            let sample_position_1 = load_and_reconstruct_view_space_position(uv + sample, sample_mip_level);
            let sample_position_2 = load_and_reconstruct_view_space_position(uv - sample, sample_mip_level);

            let sample_difference_1 = sample_position_1 - pixel_position;
            let sample_difference_2 = sample_position_2 - pixel_position;

            processSample(sample_difference_1, view_vec, -1.0, n, &bitmask);
            processSample(sample_difference_2, view_vec, 1.0, n, &bitmask);
        }

        occluded_sample_count += countOneBits(bitmask);
    }

    let visibility = clamp(1.0 - f32(occluded_sample_count) / (slice_count * SECTOR_COUNT), 0.03, 1.0);

    @if(HALF_RESOLUTION)
    textureStore(half_ao_samples, vec2<i32>(global_id.xy),
        vec4<u32>(pack_half_ao_sample(encoded_normal, pixel_depth, visibility, sample_offset), 0u, 0u));
    @else
    textureStore(ambient_occlusion, pixel_coordinates, vec4<f32>(visibility, 0.0, 0.0, 0.0));
}
