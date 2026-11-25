@group(0) @binding(0) var static_depth: texture_depth_2d;

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let corners = array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.));
    return vec4f(corners[index], 0., 1.);
}

@fragment
fn fragment(@builtin(position) pixel: vec4f) -> @builtin(frag_depth) f32 {
    return textureLoad(static_depth, vec2i(pixel.xy), 0);
}
