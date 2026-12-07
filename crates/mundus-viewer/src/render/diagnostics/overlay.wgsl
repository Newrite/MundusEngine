struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) color: vec4f,
}

@vertex
fn vertex(@location(0) position: vec2f, @location(1) color: vec4f) -> Vertex {
    return Vertex(vec4f(position, 0.0, 1.0), color);
}

@fragment
fn fragment(input: Vertex) -> @location(0) vec4f {
    // Match egui's premultiplied sRGB vertex color with a white texture.
    let srgb = input.color.rgb;
    let rgb = select(pow((srgb + 0.055) / 1.055, vec3f(2.4)), srgb / 12.92, srgb < vec3f(0.04045));
    return vec4f(rgb, input.color.a);
}
