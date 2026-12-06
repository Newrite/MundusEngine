@if(PREPASS_PIPELINE)
import package::prepass::io::VertexOutput;
@else
import package::render::forward_io::VertexOutput;

@if(VISIBILITY_RANGE_DITHER)
import package::render::pbr_functions::visibility_range_dither;
@if(MAY_DISCARD && !DIAGNOSTIC_POINTS)
import package::render::{pbr_functions::alpha_discard, pbr_fragment::pbr_input_from_standard_material};

@if(UNCLIPPED_DEPTH_ORTHO_EMULATION && !DIAGNOSTIC_OVERDRAW)
struct Output {
    @location(0) value: vec4<f32>,
    @if(DIAGNOSTIC_COLOR)
    @location(1) coverage: f32,
    @builtin(frag_depth) depth: f32,
}
@else
struct Output {
    @location(0) value: vec4<f32>,
    @if(DIAGNOSTIC_COLOR)
    @location(1) coverage: f32,
}

@fragment
fn fragment(
    input: VertexOutput,
    @if(MAY_DISCARD && !DIAGNOSTIC_POINTS)
    @builtin(front_facing) front: bool,
    @if(DIAGNOSTIC_DENSITY)
    @builtin(barycentric_no_perspective) barycentric: vec3<f32>,
) -> Output {
@if(DIAGNOSTIC_DENSITY) {
    // Two affine barycentric gradients form the inverse edge matrix in raster pixels.
    let x = dpdxFine(barycentric.xy);
    let y = dpdyFine(barycentric.xy);
    let density = 2.0 * abs(x.x * y.y - x.y * y.x);
}

@if(VISIBILITY_RANGE_DITHER && !DIAGNOSTIC_POINTS)
    visibility_range_dither(input.position, input.visibility_range_dither);
@if(MAY_DISCARD && !DIAGNOSTIC_POINTS) {
    let material = pbr_input_from_standard_material(input, front).material;
    _ = alpha_discard(material.flags, material.alpha_cutoff, material.base_color);
}

    var output: Output;
@if(UNCLIPPED_DEPTH_ORTHO_EMULATION && !DIAGNOSTIC_OVERDRAW)
    output.depth = input.unclipped_depth;
@if(DIAGNOSTIC_VERTICES)
    output.value = vec4(input.world_position.xyz, 1.0);
@elif(DIAGNOSTIC_NORMALS && VERTEX_NORMALS)
    output.value = vec4(input.world_normal, 1.0);
@elif(DIAGNOSTIC_NORMALS)
    output.value = vec4(0.0, 0.0, 0.0, -1.0);
@elif(DIAGNOSTIC_COLOR && VERTEX_COLORS) {
    output.value = input.color;
    output.coverage = 1.0;
}
@elif(DIAGNOSTIC_COLOR) {
    output.value = vec4(0.0);
    output.coverage = -1.0;
}
@elif(DIAGNOSTIC_DENSITY)
    output.value = vec4(density, 0.0, 0.0, 1.0);
@else
    output.value = vec4(1.0);
    return output;
}
