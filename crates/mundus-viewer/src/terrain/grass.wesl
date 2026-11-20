import bevy_pbr::{
    decal::clustered::apply_decals,
    render::{
        forward_io::{FragmentOutput, VertexOutput},
        pbr_fragment::pbr_input_from_standard_material,
        pbr_functions::{alpha_discard, apply_pbr_lighting, main_pass_post_lighting_processing},
    },
};

@group(constants::MATERIAL_BIND_GROUP) @binding(100) var tufts: texture_2d<f32>;
@group(constants::MATERIAL_BIND_GROUP) @binding(101) var tuft_sampler: sampler;
@group(constants::MATERIAL_BIND_GROUP) @binding(102) var<uniform> tile_meters: vec4<f32>;

fn detail_weight(dx: vec2<f32>, dy: vec2<f32>) -> f32 {
    // The mip chain filters individual stems. Fade the remaining tuft contrast
    // once a pixel covers several clumps, including steep grazing views.
    let footprint = max(length(dx), length(dy));
    return 1.0 - smoothstep(0.07, 0.23, footprint);
}

@fragment
fn fragment(in: VertexOutput, @builtin(front_facing) is_front: bool) -> FragmentOutput {
    var pbr = pbr_input_from_standard_material(in, is_front);
    // The shared terrain vertex color carries coverage in its alpha slot.
    // Opaque alpha_discard restores coverage for normal stock lighting.
    let coverage = clamp(in.color.a, 0.0, 1.0);
    pbr.material.base_color = alpha_discard(
        pbr.material.flags, pbr.material.alpha_cutoff, pbr.material.base_color,
    );

    let xz = in.world_position.xz;
    let mid_uv = xz / tile_meters.x;
    let fine_uv = vec2(0.8 * xz.x + 0.6 * xz.y, -0.6 * xz.x + 0.8 * xz.y)
        / tile_meters.y + vec2(0.21, 0.43);
    let mid_dx = dpdx(mid_uv);
    let mid_dy = dpdy(mid_uv);
    let fine_dx = dpdx(fine_uv);
    let fine_dy = dpdy(fine_uv);
    let mid_weight = coverage * detail_weight(mid_dx, mid_dy);
    let fine_weight = coverage * detail_weight(fine_dx, fine_dy);
    if mid_weight > 0.0 {
        let mid = textureSampleGrad(tufts, tuft_sampler, mid_uv, mid_dx, mid_dy);
        let mid_light = 1.10 - 0.78 * mid.r + 0.48 * mid.g;
        var gain = mix(1.0, mid_light, mid_weight);
        if fine_weight > 0.0 {
            let fine = textureSampleGrad(tufts, tuft_sampler, fine_uv, fine_dx, fine_dy);
            let fine_light = 1.08 - 0.30 * fine.r + 0.27 * fine.g;
            gain *= mix(1.0, fine_light, fine_weight);
        }
        let color = pbr.material.base_color.rgb * gain;
        pbr.material.base_color = vec4(color, pbr.material.base_color.a);
        let slope = (mid.ba * 2.0 - 1.0) * mid_weight * 0.16;
        let nudge = vec3(-slope.x, 0.0, -slope.y);
        pbr.N = normalize(pbr.N + nudge - pbr.N * dot(pbr.N, nudge));
        pbr.material.perceptual_roughness = mix(
            pbr.material.perceptual_roughness, 0.91 - 0.15 * mid.g, mid_weight,
        );
    }
    apply_decals(&pbr);
    var out: FragmentOutput;
    out.color = main_pass_post_lighting_processing(pbr, apply_pbr_lighting(pbr));
    return out;
}
