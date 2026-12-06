@group(0) @binding(0) var selected_depth: texture_depth_2d;
@group(0) @binding(1) var scene_depth: texture_depth_2d;

struct VertexOutput {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}

fn neighbor(uv: vec2f, dimensions: vec2u, weight: f32) -> f32 {
    let p = vec2i(floor(uv * vec2f(dimensions)));
    if any(p < vec2i(0)) || any(p >= vec2i(dimensions)) {
        return 0.0;
    }
    let object = textureLoad(selected_depth, p, 0);
    if object == 0.0 {
        return 0.0;
    }
    let scene = textureLoad(scene_depth, p, 0);
    // Both depths use the same jittered eye and reverse Z. Allow rounding in
    // the depth replay before treating a closer surface as an occluder.
    let hidden = scene > object + max(object * 0.000005, 0.00000001);
    return weight * select(0.94, 0.30, hidden);
}

@fragment
fn fragment(in: VertexOutput) -> @location(0) vec4f {
    let dimensions = textureDimensions(selected_depth);
    let dx = dpdx(in.uv);
    let dy = dpdy(in.uv);
    let p = clamp(vec2i(in.uv * vec2f(dimensions)), vec2i(0), vec2i(dimensions) - vec2i(1));
    if textureLoad(selected_depth, p, 0) > 0.0 {
        discard;
    }
    // Grow the union's outside edge one physical pixel, with lower diagonal
    // coverage. Every edge sample tests depth at its covered neighbor.
    var coverage = max(neighbor(in.uv + dx, dimensions, 1.0), neighbor(in.uv - dx, dimensions, 1.0));
    coverage = max(coverage, max(neighbor(in.uv + dy, dimensions, 1.0), neighbor(in.uv - dy, dimensions, 1.0)));
    coverage = max(coverage, max(neighbor(in.uv + dx + dy, dimensions, 0.55), neighbor(in.uv - dx - dy, dimensions, 0.55)));
    coverage = max(coverage, max(neighbor(in.uv + dx - dy, dimensions, 0.55), neighbor(in.uv - dx + dy, dimensions, 0.55)));
    if coverage == 0.0 {
        discard;
    }
    return vec4f(1.0, 0.48, 0.035, coverage);
}
