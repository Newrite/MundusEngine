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

fn rotate_xz(xz: vec2<f32>, c: f32, s: f32) -> vec2<f32> {
    return vec2(c * xz.x + s * xz.y, -s * xz.x + c * xz.y);
}

@fragment
fn fragment(in: VertexOutput, @builtin(front_facing) is_front: bool) -> FragmentOutput {
    var pbr = pbr_input_from_standard_material(in, is_front);
    // The shared terrain vertex color carries coverage in its alpha slot.
    // Opaque alpha_discard restores opaque output for stock lighting.
    let coverage = clamp(in.color.a, 0.0, 1.0);
    pbr.material.base_color = alpha_discard(
        pbr.material.flags, pbr.material.alpha_cutoff, pbr.material.base_color,
    );

    let xz = in.world_position.xz;
    let dx = dpdx(xz);
    let dy = dpdy(xz);
    let footprint = max(length(dx), length(dy));
    if coverage > 0.0 {
        let head_on = abs(dot(pbr.world_normal, pbr.V));
        let grazing = 1.0 - smoothstep(0.12, 0.75, head_on);
        let unresolved_blades = smoothstep(0.025, 0.18, footprint);
        // At grazing angles the blades overlap in projection. Keep the
        // filtered aggregate darker as individual blades become unresolved.
        let exposed = 1.0 - coverage;
        let canopy = (1.0 - exposed * exposed * exposed)
            * mix(0.32, 1.0, unresolved_blades) * mix(0.65, 1.0, grazing);
        var reflectance = mix(0.63, 0.21, grazing);
        let relative_footprint = footprint / tile_meters.x;
        let mid_weight = 1.0 - smoothstep(0.17, 0.43, relative_footprint);
        if mid_weight > 0.0 {
            let mid = textureSampleGrad(
                tufts, tuft_sampler, xz / tile_meters.x, dx / tile_meters.x, dy / tile_meters.x,
            );
            reflectance += mid_weight * (0.52 * (mid.g - 0.14) - 0.28 * (mid.r - 0.18));
            let slope = (mid.ba * 2.0 - 1.0) * (canopy * mid_weight * 0.24);
            let nudge = vec3(-slope.x, 0.0, -slope.y);
            pbr.N = normalize(pbr.N + nudge - pbr.N * dot(pbr.N, nudge));
            pbr.material.perceptual_roughness = mix(
                pbr.material.perceptual_roughness, 0.94 - 0.19 * mid.g, canopy * mid_weight,
            );
        }

        let fine_weight = 1.0 - smoothstep(0.08, 0.22, footprint / tile_meters.y);
        // Fine detail is gone by the time the broad pattern enters. This
        // keeps the texture cost at two samples through the transitions.
        if fine_weight > 0.0 {
            let fine = textureSampleGrad(
                tufts, tuft_sampler,
                rotate_xz(xz, 0.8, 0.6) / tile_meters.y + vec2(0.21, 0.43),
                rotate_xz(dx, 0.8, 0.6) / tile_meters.y,
                rotate_xz(dy, 0.8, 0.6) / tile_meters.y,
            );
            reflectance += fine_weight * (0.24 * (fine.g - 0.14) - 0.12 * (fine.r - 0.18));
        } else {
            let broad_weight = smoothstep(0.04, 0.16, relative_footprint)
                * (1.0 - smoothstep(0.60, 1.45, relative_footprint));
            if broad_weight > 0.0 {
                let broad_scale = 0.25 / tile_meters.x;
                let broad = textureSampleGrad(
                    tufts, tuft_sampler,
                    (rotate_xz(xz, 0.6, -0.8) * broad_scale) + vec2(0.39, 0.17),
                    rotate_xz(dx, 0.6, -0.8) * broad_scale,
                    rotate_xz(dy, 0.6, -0.8) * broad_scale,
                );
                reflectance += broad_weight * (0.26 * (broad.g - 0.14) - 0.16 * (broad.r - 0.18));
            }
        }
        let gain = mix(1.0, clamp(reflectance, 0.13, 1.08), canopy);
        let color = pbr.material.base_color.rgb * gain;
        pbr.material.base_color = vec4(color, pbr.material.base_color.a);
    }
    apply_decals(&pbr);
    var out: FragmentOutput;
    out.color = main_pass_post_lighting_processing(pbr, apply_pbr_lighting(pbr));
    return out;
}
