import bevy_pbr::render::{forward_io::{Vertex, decompress_vertex}, mesh_view_bindings::view};

@group(constants::MATERIAL_BIND_GROUP) @binding(0) var portal_image: texture_2d<f32>;
@group(constants::MATERIAL_BIND_GROUP) @binding(1) var portal_sampler: sampler;
@group(constants::MATERIAL_BIND_GROUP) @binding(2) var<uniform> origin_ready: vec4<f32>;
@group(constants::MATERIAL_BIND_GROUP) @binding(3) var<uniform> right_width: vec4<f32>;
@group(constants::MATERIAL_BIND_GROUP) @binding(4) var<uniform> up_height: vec4<f32>;
@group(constants::MATERIAL_BIND_GROUP) @binding(5) var<uniform> opening: vec2<f32>;

@vertex
fn vertex(in: Vertex) -> @builtin(position) vec4<f32> {
    let v = decompress_vertex(in, in.instance_index);
    return vec4(v.position.xy, 0.5, 1.0);
}

struct Pixel {
    @location(0) color: vec4<f32>,
    @builtin(frag_depth) depth: f32,
}

@fragment
fn fragment(@builtin(position) frag: vec4<f32>) -> Pixel {
    let uv = (frag.xy - view.viewport.xy) / view.viewport.zw;
    let ndc = uv * vec2(2.0, -2.0) + vec2(-1.0, 1.0);
    // Infinite reverse-Z maps z=0 to a direction, with homogeneous w=0.
    let ray = (view.world_from_clip * vec4(ndc, 0.0, 1.0)).xyz;
    let normal = cross(right_width.xyz, up_height.xyz);
    let denominator = dot(ray, normal);
    if denominator >= -0.000001 { discard; }
    let t = dot(origin_ready.xyz - view.world_position, normal) / denominator;
    if t < 0.0 { discard; }
    let hit = view.world_position + ray * t;
    let delta = hit - origin_ready.xyz;
    let local = abs(vec2(dot(delta, right_width.xyz), dot(delta, up_height.xyz)));
    if any(local > vec2(right_width.w, up_height.w)) { discard; }
    let clip = view.clip_from_world * vec4(hit, 1.0);
    var out: Pixel;
    // At distances below the main near plane the aperture still covers the
    // correct rays. Real source foreground geometry retains its hardware depth.
    out.depth = clamp(clip.z / max(clip.w, 0.000001), 0.0, 1.0);
    out.color = vec4(0.035,0.052,0.067,1.0);
    if origin_ready.w > 0.5 && all(local <= opening) {
        out.color = textureSampleLevel(portal_image,portal_sampler,uv,0.0);
    }
    return out;
}
