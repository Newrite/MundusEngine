// Fixed-receiver inspection of the standard deferred pass and the bound ambient cube.
// Output is independent of probe intensity: both experiment arms read the same atlas.
struct Pixel {
    rgba: vec4f,
    depths: vec2f,
    pass_id: u32,
    gain: f32,
    gbuffer: vec4u,
    normal: vec4f,
    x: vec4f,
    y: vec4f,
    z: vec4f,
}
struct Samples {
    pixels: array<vec2u, 2>,
    world_from_clip: mat4x4f,
    viewport: vec4f,
    results: array<Pixel, 2>,
}
// Prefix of bevy_pbr/render/mesh_view_types.wesl LightProbes. The bound range
// is the actual camera's dynamically offset LightProbesUniform buffer.
struct LightProbe {
    rows: mat3x4f, falloff: vec3f, radius: f32, bounds: vec3f, intensity: f32,
    world_position: vec3f, texture_index: i32, flags: u32,
}
struct LightProbes {
    reflections: array<LightProbe, 8>, volumes: array<LightProbe, 8>,
    reflection_count: i32, volume_count: i32,
}
@group(0) @binding(8) var<uniform> probes: LightProbes;
@group(0) @binding(0) var scene_depth: texture_depth_2d;
@group(0) @binding(1) var<storage, read_write> data: Samples;
@group(0) @binding(2) var source_depth: texture_depth_2d;
@group(0) @binding(3) var scene_color: texture_2d<f32>;
@group(0) @binding(4) var deferred: texture_2d<u32>;
@group(0) @binding(5) var lighting_id: texture_2d<u32>;
@group(0) @binding(6) var atlas: texture_3d<f32>;
@group(0) @binding(7) var atlas_sampler: sampler;

// Oct24 from the deferred material payload (bevy_pbr/deferred/types and bevy_render/utils).
fn deferred_normal(bits: u32) -> vec3f {
    let xy = vec2f(vec2u(bits, bits >> 12u) & vec2u(4095u)) / 4095.0 * 2.0 - 1.0;
    let z = 1.0 - abs(xy.x) - abs(xy.y);
    let t = saturate(-z);
    return normalize(vec3f(xy + select(vec2f(t), vec2f(-t), xy >= vec2f(0)), z));
}

@compute @workgroup_size(1)
fn receiver(@builtin(global_invocation_id) id: vec3u) {
    let p = vec2i(data.pixels[id.x]);
    let depth = textureLoad(scene_depth, p, 0);
    let source = textureLoad(source_depth, p, 0);
    let material = textureLoad(deferred, p, 0);
    let pass_id = textureLoad(lighting_id, p, 0).x;
    var sample: Pixel;
    sample.rgba = textureLoad(scene_color, p, 0);
    sample.depths = vec2f(depth, source);
    sample.gbuffer = material;
    sample.pass_id = pass_id;
    let probe = probes.volumes[0];
    sample.gain = probe.intensity;
    if probes.volume_count == 1 && probe.texture_index == 0 && (probe.flags & 12u) == 4u && pass_id == 1u && depth > 0.0 && depth == source {
        let N = deferred_normal(material.w);
        let ndc = ((vec2f(p) + 0.5 - data.viewport.xy) / data.viewport.zw * 2.0 - 1.0) * vec2f(1,-1);
        let h = data.world_from_clip * vec4f(ndc, depth, 1);
        let world = vec4f(h.xyz / h.w, 1);
        let rows = probe.rows;
        let local = vec3f(dot(rows[0], world), dot(rows[1], world), dot(rows[2], world));
        let dims = textureDimensions(atlas);
        let grid = vec3f(dims / vec3u(1,2,3));
        // Same signed, trilinearly filtered texels as light_probe/irradiance_volume.wesl.
        let uvw = clamp((local + 0.5) * grid, vec3f(0.5), grid - 0.5) / vec3f(dims);
        let side = select(vec3f(0), vec3f(0.5), N < vec3f(0));
        let edge = (1.0 - 2.0 * abs(local)) / (2.0 * max(probe.falloff, vec3f(0.0001)));
        sample.normal = vec4f(N, saturate(min(edge.x, min(edge.y, edge.z))));
        sample.x = textureSampleLevel(atlas, atlas_sampler, uvw + vec3f(0,side.x,0), 0);
        sample.y = textureSampleLevel(atlas, atlas_sampler, uvw + vec3f(0,side.y,1.0/3.0), 0);
        sample.z = textureSampleLevel(atlas, atlas_sampler, uvw + vec3f(0,side.z,2.0/3.0), 0);
    }
    data.results[id.x] = sample;
}
