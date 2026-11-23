@group(0) @binding(0) var<storage, read> words: array<u32>;
@group(0) @binding(1) var<uniform> side: u32;

@vertex
fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let clip = array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.));
    return vec4f(clip[i], 0., 1.);
}

@fragment
fn restore(@builtin(position) pixel: vec4f) -> @builtin(frag_depth) f32 {
    return bitcast<f32>(words[u32(pixel.y) * side + u32(pixel.x)]);
}
