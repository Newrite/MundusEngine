struct Params {
    viewport: vec4<u32>,
    extents: vec4<u32>,
    clip_to_view: mat4x4<f32>,
    color_space: vec4<u32>,
    world_from_clip: mat4x4<f32>,
    eye: vec4<f32>,
    aperture_origin: vec4<f32>,
    aperture_right: vec4<f32>,
    aperture_up: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read_write> samples: array<u32>;
@group(0) @binding(2) var float_source: texture_2d<f32>;
@group(0) @binding(3) var main_depth: texture_depth_2d;
@group(0) @binding(4) var prepass_depth: texture_depth_2d;
@group(0) @binding(5) var placement_ids: texture_2d<u32>;

fn index(pixel: vec2<u32>) -> u32 {
    return pixel.y * params.viewport.z + pixel.x;
}

fn depth_pixel(pixel: vec2<u32>) -> vec2<u32> {
    let fraction = (vec2<f32>(pixel) + 0.5) / vec2<f32>(params.viewport.zw);
    return params.viewport.xy + vec2<u32>(fraction * vec2<f32>(params.extents.xy));
}

fn depth_ndc(texel: vec2<u32>) -> vec2<f32> {
    let local = vec2<f32>(texel - params.viewport.xy) + 0.5;
    return (local / vec2<f32>(params.extents.xy) * 2.0 - 1.0) * vec2(1.0, -1.0);
}

// The main-eye aperture and placement picker use this rectangle association.
// Equal depth cannot identify a coplanar surface, including where the
// aperture clamps at near depth.
fn aperture_covers_placement(texel: vec2<u32>, depth: f32) -> bool {
    if params.aperture_origin.w == 0.0 { return false; }
    let h = params.world_from_clip * vec4(depth_ndc(texel), depth, 1.0);
    let point = h.xyz / h.w;
    let origin = params.aperture_origin.xyz;
    let right = params.aperture_right.xyz;
    let up = params.aperture_up.xyz;
    let normal = cross(right, up);
    let eye_z = dot(params.eye.xyz - origin, normal);
    let surface_z = dot(point - origin, normal);
    if eye_z < 0.0 || surface_z >= eye_z { return false; }
    let absolute = max(abs(origin), abs(point));
    let f32_epsilon = 1.1920929e-7;
    let tolerance = 4.0 * f32_epsilon * max(1.0, max(absolute.x, max(absolute.y, absolute.z)));
    if surface_z > tolerance { return false; }
    let hit = mix(params.eye.xyz, point, eye_z / (eye_z - surface_z)) - origin;
    let local = abs(vec2(dot(hit, right), dot(hit, up)));
    return all(local <= vec2(params.aperture_right.w, params.aperture_up.w));
}

fn srgb(linear: vec3<f32>) -> vec3<f32> {
    let rgb = clamp(linear, vec3(0.0), vec3(1.0));
    return select(1.055 * pow(rgb, vec3(1.0 / 2.4)) - 0.055, 12.92 * rgb, rgb <= vec3(0.0031308));
}

// Same Oklab conversion as the output blit in bevy_render/color_operations.wesl.
fn oklab_to_linear(c: vec3<f32>) -> vec3<f32> {
    let lms = vec3(
        c.x + 0.39633778 * c.y + 0.21580376 * c.z,
        c.x - 0.105561346 * c.y - 0.06385417 * c.z,
        c.x - 0.08948418 * c.y - 1.2914855 * c.z,
    );
    let cube = lms * lms * lms;
    return vec3(
        dot(vec3(4.0767417, -3.3077116, 0.23096994), cube),
        dot(vec3(-1.268438, 2.6097574, -0.34131938), cube),
        dot(vec3(-0.0041960863, -0.7034186, 1.7076147), cube),
    );
}

@compute @workgroup_size(8, 8)
fn final_color(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= params.viewport.zw) { return; }
    // The Bevy output blit samples nearest at the center of the physical target pixel.
    let fraction = (vec2<f32>(id.xy + params.viewport.xy) + 0.5) / vec2<f32>(params.extents.zw);
    let texel = vec2<u32>(fraction * vec2<f32>(textureDimensions(float_source)));
    let color = textureLoad(float_source, texel, 0);
    var rgb = color.rgb;
    switch params.color_space.x {
        case 1u: {} // Source is already sRGB.
        case 2u: { rgb = srgb(oklab_to_linear(rgb)); }
        default: { rgb = srgb(rgb); }
    }
    samples[index(id.xy)] = pack4x8unorm(vec4(rgb, color.a));
}

@compute @workgroup_size(8, 8)
fn linear_depth(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= params.viewport.zw) { return; }
    let texel = depth_pixel(id.xy);
    let z = textureLoad(main_depth, texel, 0);
    var metres = 0.0;
    if z > 0.0 {
        let point = params.clip_to_view * vec4(depth_ndc(texel), z, 1.0);
        metres = max(0.0, -point.z / point.w);
    }
    samples[index(id.xy)] = bitcast<u32>(metres);
}

@compute @workgroup_size(8, 8)
fn instance_id(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= params.viewport.zw) { return; }
    let texel = depth_pixel(id.xy);
    let main_z = textureLoad(main_depth, texel, 0);
    let prepass_z = textureLoad(prepass_depth, texel, 0);
    let tag = textureLoad(placement_ids, texel, 0).x;
    let offset = index(id.xy) * 2u;
    samples[offset] = tag;
    var coverage = 0u;
    if tag != 0u && main_z > 0.0 && main_z == prepass_z {
        coverage = select(1u, 2u, aperture_covers_placement(texel, main_z));
    }
    samples[offset + 1u] = coverage;
}

@compute @workgroup_size(8, 8)
fn ambient_visibility(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= params.viewport.zw) { return; }
    // The light shaders subtract the viewport origin before loading the resolved AO.
    samples[index(id.xy)] = bitcast<u32>(textureLoad(float_source, id.xy, 0).x);
}
