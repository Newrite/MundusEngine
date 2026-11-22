import bevy_render::view::View;

@group(0) @binding(0) var hdr_color: texture_2d<f32>;
@group(0) @binding(1) var opaque_depth: texture_depth_2d;
@group(0) @binding(2) var<uniform> view: View;
@if(SSR_HISTORY) @group(0) @binding(3) var previous_hdr: texture_2d<f32>;
@if(SSR_HISTORY) @group(0) @binding(4) var<uniform> previous_view: View;

@if(SSR_HISTORY)
fn temporal_color(pixel: vec2<u32>, ndc: vec2<f32>, depth: f32, current: vec3<f32>, distance: f32) -> vec3<f32> {
    if view.frame_count != previous_view.frame_count + 1u ||
        any(view.main_pass_viewport != previous_view.main_pass_viewport) ||
        !(previous_view.exposure > 0.0 && view.exposure > 0.0) { return current; }
    let world_h = view.world_from_clip * vec4(ndc, depth, 1.0);
    let world = world_h / world_h.w;
    let clip = previous_view.clip_from_world * world;
    if !(clip.w > 0.0 && clip.z > 0.0 && clip.z <= clip.w) { return current; }
    let uv = clip.xy / clip.w * vec2(0.5, -0.5) + 0.5;
    if any(uv < vec2(0.0)) || any(uv >= vec2(1.0)) { return current; }
    let old_pixel = previous_view.main_pass_viewport.xy + uv * previous_view.main_pass_viewport.zw;
    // Half-resolution exports sample full-resolution pixel centers at 2*i+1.5.
    let coord = (old_pixel - 1.5) * 0.5;
    let base = vec2<i32>(floor(coord));
    let frac = fract(coord);
    let expected = -(previous_view.view_from_world * world).z;
    let tolerance = clamp(expected * 0.002, 0.02, 0.20);
    var accumulated = vec3(0.0);
    var weight = 0.0;
    for (var y = 0; y < 2; y++) {
        for (var x = 0; x < 2; x++) {
            let cell = base + vec2(x, y);
            if any(cell < vec2(0)) || any(cell >= vec2<i32>(textureDimensions(previous_hdr))) { continue; }
            let sample = textureLoad(previous_hdr, cell, 0);
            let residual = abs(sample.a - expected);
            if sample.a <= 0.0 || residual >= tolerance { continue; }
            let w = select(1.0-frac.x, frac.x, x==1) * select(1.0-frac.y, frac.y, y==1) *
                (1.0 - smoothstep(tolerance*0.5, tolerance, residual));
            accumulated += sample.rgb * w;
            weight += w;
        }
    }
    if weight <= 0.01 { return current; }
    var lo = current;
    var hi = current;
    let offsets = array(vec2(-1,0), vec2(1,0), vec2(0,-1), vec2(0,1));
    for (var i = 0u; i < 4u; i++) {
        let tap = vec2<i32>(pixel) + offsets[i];
        if any(tap < vec2<i32>(view.main_pass_viewport.xy)) ||
            any(tap >= vec2<i32>(view.main_pass_viewport.xy + view.main_pass_viewport.zw)) ||
            any(tap >= vec2<i32>(textureDimensions(hdr_color))) { continue; }
        let tap_depth = textureLoad(opaque_depth, tap, 0);
        if tap_depth <= 0.0 { continue; }
        let tap_uv = (vec2<f32>(tap) + 0.5 - view.main_pass_viewport.xy) / view.main_pass_viewport.zw;
        let p = view.view_from_clip * vec4(tap_uv * vec2(2.0,-2.0) + vec2(-1.0,1.0), tap_depth, 1.0);
        if abs(-p.z / p.w - distance) > clamp(distance * 0.003, 0.03, 0.24) { continue; }
        let rgb = textureLoad(hdr_color, tap, 0).rgb;
        lo = min(lo, rgb); hi = max(hi, rgb);
    }
    // Changes in illumination on an unchanged surface still get a fresh
    // neighborhood envelope. A flat surface immediately adopts its new color.
    let old = accumulated * (view.exposure / previous_view.exposure) / weight;
    return mix(current, clamp(old, lo, hi), 0.65 * weight);
}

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
    let color = textureLoad(hdr_color, pixel, 0).rgb;
    @if(SSR_HISTORY) return vec4(temporal_color(pixel, ndc, depth, color, distance), distance);
    @else return vec4(color, distance);
}
