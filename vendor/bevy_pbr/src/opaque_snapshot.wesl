import bevy_render::view::View;

@group(0) @binding(0) var hdr_color: texture_2d<f32>;
@group(0) @binding(1) var opaque_depth: texture_depth_2d;
@group(0) @binding(2) var<uniform> view: View;

@fragment
fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let size = textureDimensions(hdr_color);
    @if(!PLANAR_EXPORT) let pixel = min(vec2<u32>(position.xy) * 2u + 1u, size - 1u);
    @if(PLANAR_EXPORT) let pixel = min(vec2<u32>(position.xy), size - 1u);
    let uv = (vec2<f32>(pixel) + 0.5 - view.main_pass_viewport.xy) / view.main_pass_viewport.zw;
    if any(uv < vec2(0.0)) || any(uv >= vec2(1.0)) { return vec4(0.0); }
    let depth = textureLoad(opaque_depth, pixel, 0);
    if depth <= 0.0 { return vec4(0.0); }
    let ndc = uv * vec2(2.0, -2.0) + vec2(-1.0, 1.0);
    let p = view.view_from_clip * vec4(ndc, depth, 1.0);
    let distance = -p.z / p.w;
    if !(distance > 0.0 && distance < 65504.0) { return vec4(0.0); }
    return vec4(textureLoad(hdr_color, pixel, 0).rgb, distance);
}
