//! Reconstruct one full-resolution visibility from nearby half-resolution samples.

import bevy_render::view::View;
import package::ssao::utils::unpack_half_ao_normal;
@if(AO_GUIDES) import package::ssao::utils::pack_ao_normal;
@if(AO_DEPTH_NORMALS) import package::ssao::geometry_normals::geometric_normal;

@group(0) @binding(0) var half_ao_samples: texture_2d<u32>;
@group(0) @binding(1) var preprocessed_depth: texture_2d<f32>;
@if(AO_DEPTH_NORMALS)
@group(0) @binding(2) var geometric_depth: texture_depth_2d;
@else
@group(0) @binding(2) var normals: texture_2d<f32>;
@if(USE_R16FLOAT)
@group(0) @binding(3) var ambient_occlusion: texture_storage_2d<r16float, write>;
@else
@group(0) @binding(3) var ambient_occlusion: texture_storage_2d<r32float, write>;
@if(AO_GUIDES)
@group(0) @binding(4) var center_normals_probe: texture_storage_2d<r32uint, write>;
@group(1) @binding(2) var<uniform> view: View;
@if(AO_DEPTH_NORMALS)
@group(1) @binding(0) var point_clamp_sampler: sampler;

fn reconstruction_weight(center_depth: f32, center_normal: vec3<f32>, guide: vec2<u32>) -> f32 {
    let depth = bitcast<f32>(guide.y & 0xffffff00u);
    let depth_range = 0.025 * max(center_depth, depth);
    let depth_weight = saturate(1.0 - abs(center_depth - depth) / depth_range);
    let normal_weight = saturate((dot(center_normal, unpack_half_ao_normal(guide.x)) - 0.9) * 10.0);
    return depth_weight * normal_weight;
}

@compute
@workgroup_size(8, 8, 1)
fn reconstruct_half(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let output_size = textureDimensions(ambient_occlusion);
    if any(global_id.xy >= output_size) {
        return;
    }
    let pixel = vec2<i32>(global_id.xy);
    let center_depth = textureLoad(preprocessed_depth, pixel, 0).r;
    if center_depth == 0.0 {
        @if(AO_GUIDES)
        textureStore(center_normals_probe, pixel, vec4<u32>(0u));
        textureStore(ambient_occlusion, pixel, vec4<f32>(1.0));
        return;
    }
    @if(AO_DEPTH_NORMALS)
    let encoded_normal = geometric_normal(geometric_depth, point_clamp_sampler, pixel, view);
    @else
    let encoded_normal = textureLoad(normals, pixel + vec2<i32>(view.viewport.xy), 0).xyz;
    @if(AO_GUIDES)
    textureStore(center_normals_probe, pixel, vec4<u32>(pack_ao_normal(encoded_normal), 0u, 0u, 0u));
    let center_normal = normalize(encoded_normal * 2.0 - 1.0);
    let max_index = vec2<i32>(textureDimensions(half_ao_samples)) - 1;
    let home = pixel / 2;
    // Include the owning tile for thin geometry. Alternate the long axis at
    // native pixel frequency and put the short arm opposite the pixel phase.
    // This broadens the same four reads without a persistent filter direction.
    let phase = pixel & vec2<i32>(1);
    let horizontal = phase.x == phase.y;
    let axis = select(vec2<i32>(0, 1), vec2<i32>(1, 0), horizontal);
    let short_arm = select(vec2<i32>(1 - 2 * phase.x, 0),
        vec2<i32>(0, 1 - 2 * phase.y), horizontal);
    let offsets = array<vec2<i32>, 4>(vec2<i32>(0), -axis, axis, short_arm);
    var sum = 0.0;
    var weight_sum = 0.0;
    for (var i = 0; i < 4; i += 1) {
        let tap = clamp(home + offsets[i], vec2<i32>(0), max_index);
        let guide = textureLoad(half_ao_samples, tap, 0).xy;
        let weight = reconstruction_weight(center_depth, center_normal, guide);
        sum += f32(guide.y & 255u) * weight;
        weight_sum += weight;
    }
    // A thin foreground surface may have no matching half-resolution sample.
    // In that case leave it unoccluded instead of blurring the background in.
    var visibility = 1.0;
    if weight_sum > 0.0001 {
        visibility = sum / (255.0 * weight_sum);
    }
    textureStore(ambient_occlusion, pixel, vec4<f32>(visibility, 0.0, 0.0, 0.0));
}
