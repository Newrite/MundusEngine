@if(PREPASS_PIPELINE && !DIAGNOSTIC_PRODUCER_OPAQUE)
import package::prepass::io::VertexOutput;
@elif(!DIAGNOSTIC_PRODUCER_OPAQUE)
import package::render::forward_io::VertexOutput;

@if(VISIBILITY_RANGE_DITHER && !DIAGNOSTIC_POINTS && !DIAGNOSTIC_PRODUCER_OPAQUE)
import package::render::pbr_functions::visibility_range_dither;
@if(MAY_DISCARD && !DIAGNOSTIC_POINTS && !DIAGNOSTIC_PRODUCER_OPAQUE)
import package::render::{pbr_functions::alpha_discard, pbr_fragment::pbr_input_from_standard_material};

@if(UNCLIPPED_DEPTH_ORTHO_EMULATION && !DIAGNOSTIC_OVERDRAW && !DIAGNOSTIC_PRODUCER_OPAQUE)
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
    @if(!DIAGNOSTIC_PRODUCER_OPAQUE)
    input: VertexOutput,
    @if(MAY_DISCARD && !DIAGNOSTIC_POINTS && !DIAGNOSTIC_PRODUCER_OPAQUE)
    @builtin(front_facing) front: bool,
    @if(DIAGNOSTIC_WIRE || DIAGNOSTIC_DENSITY)
    @builtin(barycentric_no_perspective) barycentric: vec3<f32>,
) -> Output {
@if(DIAGNOSTIC_WIRE || DIAGNOSTIC_DENSITY) {
    let x = dpdxFine(barycentric);
    let y = dpdyFine(barycentric);
    @if(DIAGNOSTIC_WIRE) {
        // Each coordinate is zero at one triangle edge and its gradient
        // gives the perpendicular slope in raster pixels. Filled raster keeps
        // edge probes on the same samples as the actual opaque surface.
        let gradient = sqrt(x * x + y * y);
        let edge = select(0.0, 1.0, any(barycentric <= gradient));
    }
    @if(DIAGNOSTIC_DENSITY)
    let density = 2.0 * abs(x.x * y.y - x.y * y.x);
}

@if(DIAGNOSTIC_TERRAIN)
    let producer = 2.0;
@elif(DIAGNOSTIC_GRASS)
    let producer = 3.0;
@elif(DIAGNOSTIC_WIRE || DIAGNOSTIC_DENSITY)
    let producer = 1.0;

@if(VISIBILITY_RANGE_DITHER && !DIAGNOSTIC_POINTS && !DIAGNOSTIC_PRODUCER_OPAQUE)
    visibility_range_dither(input.position, input.visibility_range_dither);
@if(MAY_DISCARD && !DIAGNOSTIC_POINTS && !DIAGNOSTIC_PRODUCER_OPAQUE) {
    let material = pbr_input_from_standard_material(input, front).material;
    _ = alpha_discard(material.flags, material.alpha_cutoff, material.base_color);
}

    var output: Output;
@if(UNCLIPPED_DEPTH_ORTHO_EMULATION && !DIAGNOSTIC_OVERDRAW && !DIAGNOSTIC_PRODUCER_OPAQUE)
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
@elif(DIAGNOSTIC_WIRE)
    output.value = vec4(edge, 0.0, 0.0, producer);
@elif(DIAGNOSTIC_DENSITY)
    output.value = vec4(density, 0.0, 0.0, producer);
@else
    output.value = vec4(1.0);
    return output;
}
