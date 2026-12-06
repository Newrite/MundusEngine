import package::{
    prepass::utils as prepass_utils,
    render::{
        pbr_types::STANDARD_MATERIAL_FLAGS_UNLIT_BIT,
        pbr_functions,
        pbr_lighting as lighting,
        mesh_view_bindings::{deferred_prepass_texture, view},
    },
    deferred::{
        functions::pbr_input_from_deferred_gbuffer,
        types::unpack_unorm3x4_plus_unorm_20_,
    },
};

@if(SCREEN_SPACE_AMBIENT_OCCLUSION) import package::render::mesh_view_bindings::screen_space_ambient_occlusion_texture;
@if(SCREEN_SPACE_AMBIENT_OCCLUSION) import package::ssao::utils::ssao_multibounce;

struct FullscreenVertexOutput {
    @builtin(position)
    position: vec4<f32>,
    @location(0)
    uv: vec2<f32>,
};

struct PbrDeferredLightingDepthId {
    depth_id: u32, // limited to u8
    @if(SIXTEEN_BYTE_ALIGNMENT)
    // WebGL2 structs must be 16 byte aligned.
    _webgl2_padding_0: f32,
    @if(SIXTEEN_BYTE_ALIGNMENT)
    _webgl2_padding_1: f32,
    @if(SIXTEEN_BYTE_ALIGNMENT)
    _webgl2_padding_2: f32,
}
@group(2) @binding(0)
var<uniform> depth_id: PbrDeferredLightingDepthId;

@if(DEFERRED_FRAME_DIAGNOSTIC)
struct DiagnosticFrame {
    rect: vec4u,
    // Address zero is reserved for the coverage marker. A zero channel offset
    // skips that write. The remaining members match DeferredDiagnosticParams.
    offsets: array<vec4u, 2>,
    stride: vec4u,
}

@if(DEFERRED_FRAME_DIAGNOSTIC)
@group(3) @binding(0) var<uniform> diagnostic_frame: DiagnosticFrame;
@if(DEFERRED_FRAME_DIAGNOSTIC)
@group(3) @binding(1) var diagnostic_pass_ids: texture_2d<u32>;
@if(DEFERRED_FRAME_DIAGNOSTIC)
@group(3) @binding(2) var<storage, read_write> diagnostic_words: array<u32>;

@if(DEFERRED_FRAME_DIAGNOSTIC)
fn write_scalar(base: u32, at: u32, value: f32) {
    if at != 0u {
        diagnostic_words[base + at] = bitcast<u32>(value);
    }
}

@if(DEFERRED_FRAME_DIAGNOSTIC)
fn write_rgb(base: u32, at: u32, value: vec3f) {
    if at != 0u {
        let bits = bitcast<vec3u>(value);
        diagnostic_words[base + at] = bits.x;
        diagnostic_words[base + at + 1u] = bits.y;
        diagnostic_words[base + at + 2u] = bits.z;
    }
}

@vertex
fn vertex(@builtin(vertex_index) vertex_index: u32) -> FullscreenVertexOutput {
    // See the full screen vertex shader for explanation above for how this works.
    let uv = vec2<f32>(f32(vertex_index >> 1u), f32(vertex_index & 1u)) * 2.0;
    // Depth is stored as unorm, so we are dividing the u8 depth_id by 255.0 here.
    let clip_position = vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), f32(depth_id.depth_id) / 255.0, 1.0);

    return FullscreenVertexOutput(clip_position, uv);
}

@fragment
fn fragment(in: FullscreenVertexOutput) -> @location(0) vec4<f32> {
    var frag_coord = vec4(in.position.xy, 0.0, 0.0);

    @if(DEFERRED_FRAME_DIAGNOSTIC) {
        // Fragment storage writes may execute before the hardware depth test.
        // Match the exact ID that the stock fullscreen draw tests in depth.
        let id = textureLoad(diagnostic_pass_ids, vec2i(frag_coord.xy), 0).x;
        if id != depth_id.depth_id {
            discard;
        }
    }

    let deferred_data = textureLoad(deferred_prepass_texture, vec2<i32>(frag_coord.xy), 0);

    @if(WEBGL2)
    frag_coord.z = unpack_unorm3x4_plus_unorm_20_(deferred_data.b).w;
    @elif(DEPTH_PREPASS)
    frag_coord.z = prepass_utils::prepass_depth(in.position, 0u);

    var pbr_input = pbr_input_from_deferred_gbuffer(frag_coord, deferred_data);
    var output_color = vec4(0.0);

    // NOTE: Unlit bit not set means == 0 is true, so the true case is if lit
    if ((pbr_input.material.flags & STANDARD_MATERIAL_FLAGS_UNLIT_BIT) == 0u) {

@if(SCREEN_SPACE_AMBIENT_OCCLUSION) {
        let ssao_tex_pos = vec2<i32>(in.position.xy - view.viewport.xy);
        let ssao = textureLoad(screen_space_ambient_occlusion_texture, ssao_tex_pos, 0i).r;
        let ssao_multibounce = ssao_multibounce(ssao, pbr_input.material.base_color.rgb);
        pbr_input.diffuse_occlusion = min(pbr_input.diffuse_occlusion, ssao_multibounce);

        // Neubelt and Pettineo 2013, "Crafting a Next-gen Material Pipeline for The Order: 1886"
        let NdotV = max(dot(pbr_input.N, pbr_input.V), 0.0001); 
        var perceptual_roughness: f32 = pbr_input.material.perceptual_roughness;
        let roughness = lighting::perceptualRoughnessToRoughness(perceptual_roughness);
        // Use SSAO to estimate the specular occlusion.
        // Lagarde and Rousiers 2014, "Moving Frostbite to Physically Based Rendering"
        pbr_input.specular_occlusion =  saturate(pow(NdotV + ssao, exp2(-16.0 * roughness - 1.0)) - 1.0 + ssao);
}

        output_color = pbr_functions::apply_pbr_lighting(pbr_input);
    } else {
        output_color = pbr_input.material.base_color;
    }

    @if(DEFERRED_FRAME_DIAGNOSTIC) {
        let pixel = vec2u(in.position.xy);
        let at = pixel - diagnostic_frame.rect.xy;
        if all(pixel >= diagnostic_frame.rect.xy) && all(at < diagnostic_frame.rect.zw) {
            let base = (at.y * diagnostic_frame.rect.z + at.x) * diagnostic_frame.stride.x;
            let lit = (pbr_input.material.flags & STANDARD_MATERIAL_FLAGS_UNLIT_BIT) == 0u;
            diagnostic_words[base] = select(1u, 2u, lit);
            let surface = diagnostic_frame.offsets[0];
            write_rgb(base, surface.x, pbr_input.material.base_color.rgb);
            write_scalar(base, surface.y, pbr_input.material.perceptual_roughness);
            write_scalar(base, surface.z, pbr_input.material.metallic);
            write_rgb(base, surface.w, pbr_input.N);
            if lit {
                let light = diagnostic_frame.offsets[1];
                let sample = pbr_functions::deferred_lighting_sample;
                write_rgb(base, light.x, sample.direct);
                write_rgb(base, light.y, sample.indirect);
                write_scalar(base, light.z, sample.gi);
                if light.w != 0u {
                    let shadow = base + light.w;
                    diagnostic_words[shadow] = bitcast<u32>(sample.shadow);
                    diagnostic_words[shadow + 1u] = sample.shadow_kind;
                    diagnostic_words[shadow + 2u] = sample.light_index;
                    diagnostic_words[shadow + 3u] = sample.cascade;
                    diagnostic_words[shadow + 4u] = bitcast<u32>(sample.cascade_overlap);
                }
            }
        }
    }

    output_color = pbr_functions::main_pass_post_lighting_processing(pbr_input, output_color);

    return output_color;
}
