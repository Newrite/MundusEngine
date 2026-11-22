import bevy_pbr::render::mesh_view_bindings::view;
@if(OPAQUE_SNAPSHOT && !SKIP_WATER_SSR) import bevy_pbr::render::mesh_view_bindings::opaque_snapshot;
@if(PLANAR_WATER && !SKIP_WATER_PLANAR) import bevy_pbr::render::mesh_view_bindings::{planar_water_view, planar_water_capture};
import bevy_pbr::render::view_transformations::{direction_world_to_view, ndc_to_uv, position_world_to_view};

// RGB is scene-linear radiance. Alpha is confidence; zero keeps the prefiltered environment.
@if(OPAQUE_SNAPSHOT && !SKIP_WATER_SSR)
fn screen_hit(world: vec3<f32>, normal: vec3<f32>, toward_eye: vec3<f32>) -> vec4<f32> {
    if view.exposure <= 0.0 ||
        any(textureDimensions(opaque_snapshot) < vec2<u32>(2)) { return vec4(0.0); }
    let origin = position_world_to_view(world + normal * 0.025);
    let dir = direction_world_to_view(reflect(-toward_eye, normal));
    var previous_t = 0.0;
    var previous_depth = 0.0;
    var previous_gap = 0.0;
    // Short deterministic rays for the pilot. Near contacts get closer samples.
    for (var i = 1u; i <= 40u; i++) {
        let f = f32(i) / 40.0;
        let t = 0.04 + 32.0 * f * f;
        let point = origin + dir * t;
        let sample = sample_surface(point);
        if sample.a < 0.0 { break; }
        let gap = -point.z - sample.a;
        if sample.a > 0.0 && gap >= 0.0 {
            // Stop at the first obstruction. A depth jump onto an unrelated
            // foreground occluder is not an intersection with its visible surface.
            if previous_depth <= 0.0 || previous_gap >= 0.0 { break; }
            var lo = previous_t;
            var hi = t;
            var hit = sample;
            for (var j = 0u; j < 5u; j++) {
                let mid = 0.5 * (lo + hi);
                let p = origin + dir * mid;
                let s = sample_surface(p);
                if s.a <= 0.0 { return vec4(0.0); }
                if -p.z >= s.a { hi = mid; hit = s; }
                else { lo = mid; }
            }
            let p = origin + dir * hi;
            let thickness = min(0.18, 0.035 + hit.a * 0.003);
            let residual = -p.z - hit.a;
            if !(residual >= 0.0 && residual < thickness) { break; }
            let clip = view.clip_from_view * vec4(p, 1.0);
            let uv = ndc_to_uv(clip.xy / clip.w);
            let edge = min(uv, 1.0 - uv) * view.main_pass_viewport.zw;
            let weight = smoothstep(2.0, 12.0, min(edge.x, edge.y)) *
                (1.0 - smoothstep(thickness * 0.5, thickness, residual));
            return vec4(hit.rgb / view.exposure, weight);
        }
        previous_t = t;
        previous_depth = sample.a;
        previous_gap = gap;
    }
    return vec4(0.0);
}

// Negative depth means outside this view. Zero depth is valid viewport background.
@if(OPAQUE_SNAPSHOT && !SKIP_WATER_SSR)
fn sample_surface(p: vec3<f32>) -> vec4<f32> {
    let clip = view.clip_from_view * vec4(p, 1.0);
    if clip.w <= 0.0 || clip.z < 0.0 || clip.z > clip.w { return vec4(0.0, 0.0, 0.0, -1.0); }
    let uv = ndc_to_uv(clip.xy / clip.w);
    if any(uv < vec2(0.0)) || any(uv >= vec2(1.0)) { return vec4(0.0, 0.0, 0.0, -1.0); }
    let pixel = vec2<u32>(view.main_pass_viewport.xy + uv * view.main_pass_viewport.zw);
    let cell = pixel / 2u;
    if any(cell >= textureDimensions(opaque_snapshot)) { return vec4(0.0, 0.0, 0.0, -1.0); }
    return textureLoad(opaque_snapshot, cell, 0);
}

// The mirror's ordinary right-handed basis already includes the horizontal reversal.
// Linear depth stays positive for a written black object. Cleared sky has zero depth.
@if(PLANAR_WATER && !SKIP_WATER_PLANAR)
fn planar_sample(clip: vec4<f32>) -> vec4<f32> {
    if clip.w <= 0.0 { return vec4(0.0); }
    let uv = ndc_to_uv(clip.xy / clip.w);
    if any(uv < vec2(0.0)) || any(uv >= vec2(1.0)) { return vec4(0.0); }
    return textureLoad(planar_water_capture, vec2<u32>(uv * vec2<f32>(textureDimensions(planar_water_capture))), 0);
}

@if(PLANAR_WATER && !SKIP_WATER_PLANAR)
fn planar_hit(world: vec3<f32>, normal: vec3<f32>, toward_eye: vec3<f32>) -> vec4<f32> {
    if planar_water_view.exposure <= 0.0 { return vec4(0.0); }
    let start = planar_water_view.clip_from_world * vec4(world, 1.0);
    let surface = planar_sample(start);
    if surface.a <= 0.0 { return vec4(0.0); }
    let ray = reflect(-toward_eye, normal);
    let depth_rate = -(planar_water_view.view_from_world * vec4(ray, 0.0)).z;
    let water_depth = -(planar_water_view.view_from_world * vec4(world, 1.0)).z;
    if ray.y <= 0.0 || depth_rate <= 0.001 || surface.a <= water_depth { return vec4(0.0); }
    let t = (surface.a - water_depth) / depth_rate;
    let projected = planar_water_view.clip_from_world * vec4(world + ray * t, 1.0);
    if projected.w <= 0.0 || projected.z < 0.0 || projected.z > projected.w { return vec4(0.0); }
    let hit = planar_sample(projected);
    let uv = ndc_to_uv(projected.xy / projected.w);
    if hit.a <= water_depth || abs(hit.a - surface.a) > max(0.12, surface.a * 0.05) { return vec4(0.0); }
    let edge = min(uv, 1.0 - uv) * vec2<f32>(textureDimensions(planar_water_capture));
    return vec4(hit.rgb / planar_water_view.exposure, smoothstep(2.0, 12.0, min(edge.x, edge.y)));
}

// SSR has first claim on the specular lobe. The remaining weight belongs to
// the compatible planar capture, then to the prefiltered probe/sky fallback.
fn reflected_radiance(world: vec3<f32>, normal: vec3<f32>, toward_eye: vec3<f32>, roughness: f32) -> vec4<f32> {
    let gloss = 1.0 - smoothstep(0.12, 0.36, roughness);
    if gloss <= 0.0 || dot(normal, toward_eye) <= 0.0 { return vec4(0.0); }
    @if(OPAQUE_SNAPSHOT && !SKIP_WATER_SSR) let screen = screen_hit(world, normal, toward_eye);
    @else let screen = vec4(0.0);
    if screen.a >= 1.0 { return vec4(screen.rgb, gloss); }
    @if(PLANAR_WATER && !SKIP_WATER_PLANAR) let planar = planar_hit(world, normal, toward_eye);
    @else let planar = vec4(0.0);
    let remaining = (1.0 - screen.a) * planar.a;
    let total = screen.a + remaining;
    if total <= 0.0 { return vec4(0.0); }
    return vec4((screen.rgb * screen.a + planar.rgb * remaining) / total, total * gloss);
}
