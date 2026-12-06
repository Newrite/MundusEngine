import package::prepass::io::VertexOutput;
import package::render::pbr_prepass_functions::prepass_sample_color_and_alpha_discard;
import package::render::pbr_functions::visibility_range_dither;

fn discard_uncovered(in: VertexOutput) {
@if(VISIBILITY_RANGE_DITHER)
    visibility_range_dither(in.position, in.visibility_range_dither);
@if(MAY_DISCARD)
    prepass_sample_color_and_alpha_discard(in);
}

@if(UNCLIPPED_DEPTH_ORTHO_EMULATION)
@fragment
fn fragment(in: VertexOutput) -> @builtin(frag_depth) f32 {
    discard_uncovered(in);
    return in.unclipped_depth;
}
@else
@fragment
fn fragment(in: VertexOutput) {
    discard_uncovered(in);
}
