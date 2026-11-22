//! Reconstruct one full-resolution visibility from nearby half-resolution samples.

import bevy_render::view::View;
import package::ssao::utils::{half_ao_sample_offset, unpack_half_ao_normal};
@if(AO_GUIDES) import package::ssao::utils::pack_ao_normal;

@group(0) @binding(0) var half_ao_samples: texture_2d<u32>;
@group(0) @binding(1) var preprocessed_depth: texture_2d<f32>;
@group(0) @binding(2) var normals: texture_2d<f32>;
@if(USE_R16FLOAT)
@group(0) @binding(3) var ambient_occlusion: texture_storage_2d<r16float, write>;
@else
@group(0) @binding(3) var ambient_occlusion: texture_storage_2d<r32float, write>;
@if(AO_GUIDES)
@group(0) @binding(4) var center_normals_probe: texture_storage_2d<r32uint, write>;
@group(1) @binding(2) var<uniform> view: View;

fn reconstruction_weight(center_depth: f32, center_normal: vec3<f32>, guide: vec2<u32>, offset: vec2<f32>) -> f32 {
    let depth = bitcast<f32>(guide.y & 0xffffff00u);
    let depth_range = 0.025 * max(center_depth, depth);
    let depth_weight = saturate(1.0 - abs(center_depth - depth) / depth_range);
    let normal_weight = saturate((dot(center_normal, unpack_half_ao_normal(guide.x)) - 0.9) * 10.0);
    return depth_weight * normal_weight / (1.0 + dot(offset, offset));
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
    let encoded_normal = textureLoad(normals, pixel + vec2<i32>(view.viewport.xy), 0).xyz;
    @if(AO_GUIDES)
    textureStore(center_normals_probe, pixel, vec4<u32>(pack_ao_normal(encoded_normal), 0u, 0u, 0u));
    let center_normal = normalize(encoded_normal * 2.0 - 1.0);
    let max_index = vec2<i32>(textureDimensions(half_ao_samples)) - 1;
    let base = vec2<i32>(floor((vec2<f32>(pixel) - 0.5) * 0.5));
    var sum = 0.0;
    var weight_sum = 0.0;
    for (var y = 0; y < 2; y += 1) {
        for (var x = 0; x < 2; x += 1) {
            let tap = clamp(base + vec2<i32>(x, y), vec2<i32>(0), max_index);
            let guide = textureLoad(half_ao_samples, tap, 0).xy;
            let sample_pixel = min(tap * 2 + half_ao_sample_offset(guide.x >> 30u), vec2<i32>(output_size) - 1);
            let offset = vec2<f32>(sample_pixel - pixel);
            let weight = reconstruction_weight(center_depth, center_normal, guide, offset);
            sum += f32(guide.y & 255u) * weight;
            weight_sum += weight;
        }
    }
    // A thin foreground surface may have no matching half-resolution sample.
    // In that case leave it unoccluded instead of blurring the background in.
    var visibility = 1.0;
    if weight_sum > 0.0001 {
        visibility = sum / (255.0 * weight_sum);
    }
    textureStore(ambient_occlusion, pixel, vec4<f32>(visibility, 0.0, 0.0, 0.0));
}
