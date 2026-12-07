struct Params {
    viewport: vec4<u32>,
    extents: vec4<u32>,
    clip_to_view: mat4x4<f32>,
    world_from_view: mat4x4<f32>,
    color_space: vec4<u32>,
    world_from_clip: mat4x4<f32>,
    eye: vec4<f32>,
    aperture_origin: vec4<f32>,
    aperture_right: vec4<f32>,
    aperture_up: vec4<f32>,
    probe: vec4<u32>,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read_write> samples: array<u32>;
@group(0) @binding(2) var float_source: texture_2d<f32>;
@group(0) @binding(3) var main_depth: texture_depth_2d;
@group(0) @binding(4) var prepass_depth: texture_depth_2d;
// R32Uint tags for instance_id, R8Uint lighting pass IDs for deferred channels.
@group(0) @binding(5) var uint_source: texture_2d<u32>;
@group(0) @binding(6) var<storage, read> producer_words: array<u32>;
@group(0) @binding(7) var<uniform> channel: vec4<u32>; // producer stride, offset, output words, requires lit material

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

fn final_sample(pixel: vec2u) -> vec4f {
    // The Bevy output blit samples nearest at the center of the physical target pixel.
    let fraction = (vec2<f32>(pixel + params.viewport.xy) + 0.5) / vec2<f32>(params.extents.zw);
    let texel = vec2<u32>(fraction * vec2<f32>(textureDimensions(float_source)));
    let color = textureLoad(float_source, texel, 0);
    var rgb = color.rgb;
    switch params.color_space.x {
        case 1u: {} // Source is already sRGB.
        case 2u: { rgb = srgb(oklab_to_linear(rgb)); }
        default: { rgb = srgb(rgb); }
    }
    return vec4(rgb, color.a);
}

@compute @workgroup_size(8, 8)
fn final_color(@builtin(global_invocation_id) id: vec3<u32>) {
    let probe = params.probe.z != 0u;
    if any(id.xy >= params.viewport.zw) || (probe && any(id.xy != vec2u(0))) { return; }
    samples[index(id.xy)] = pack4x8unorm(final_sample(select(id.xy, params.probe.xy, probe)));
}

fn depth_sample(pixel: vec2u) -> f32 {
    let texel = depth_pixel(pixel);
    let z = textureLoad(main_depth, texel, 0);
    var metres = 0.0;
    if z > 0.0 {
        let point = params.clip_to_view * vec4(depth_ndc(texel), z, 1.0);
        metres = max(0.0, -point.z / point.w);
    }
    return metres;
}

@compute @workgroup_size(8, 8)
fn linear_depth(@builtin(global_invocation_id) id: vec3<u32>) {
    let probe = params.probe.z != 0u;
    if any(id.xy >= params.viewport.zw) || (probe && any(id.xy != vec2u(0))) { return; }
    samples[index(id.xy)] = bitcast<u32>(depth_sample(select(id.xy, params.probe.xy, probe)));
}

fn id_sample(pixel: vec2u) -> vec2u {
    let texel = depth_pixel(pixel);
    let main_z = textureLoad(main_depth, texel, 0);
    let prepass_z = textureLoad(prepass_depth, texel, 0);
    let tag = textureLoad(uint_source, texel, 0).x;
    var coverage = 0u; // clear main depth
    if main_z > 0.0 {
        if tag == 0u {
            coverage = 3u; // visible opaque surface without a tag
        } else if main_z != prepass_z {
            coverage = 4u; // prepass tag belongs to another depth
        } else {
            coverage = select(1u, 2u, aperture_covers_placement(texel, main_z));
        }
    }
    return vec2u(tag, coverage);
}

@compute @workgroup_size(8, 8)
fn instance_id(@builtin(global_invocation_id) id: vec3<u32>) {
    let probe = params.probe.z != 0u;
    if any(id.xy >= params.viewport.zw) || (probe && any(id.xy != vec2u(0))) { return; }
    let sample = id_sample(select(id.xy, params.probe.xy, probe));
    let offset = index(id.xy) * 2u;
    samples[offset] = sample.x;
    samples[offset + 1u] = sample.y;
}

@compute @workgroup_size(8, 8)
fn ambient_visibility(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= params.viewport.zw) { return; }
    // Match the lighting fragment's coordinates. The resolve allocation follows
    // the physical viewport, while lighting only reads its main-pass rectangle.
    let texel = depth_pixel(id.xy);
    let at = index(id.xy) * 2u;
    samples[at] = bitcast<u32>(textureLoad(float_source, texel - params.viewport.xy, 0).x);
    samples[at + 1u] = select(1u, 0u, textureLoad(main_depth, texel, 0) > 0.0);
}



// Qualification against the current main opaque surface, before transmission
// and transparent composition. Status zero denotes a valid, possibly zero value.
fn deferred_coverage(texel: vec2<u32>, pixel_depth: f32) -> u32 {
    if pixel_depth <= 0.0 { return 1u; }
    if textureLoad(uint_source, texel, 0).x == 0u { return 2u; }
    if textureLoad(prepass_depth, texel, 0) != pixel_depth { return 3u; }
    if aperture_covers_placement(texel, pixel_depth) { return 4u; }
    return 0u;
}

@compute @workgroup_size(8, 8)
fn deferred_channel(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= params.viewport.zw) { return; }
    let texel = depth_pixel(id.xy);
    let output = index(id.xy) * channel.z;
    var status = deferred_coverage(texel, textureLoad(main_depth, texel, 0));
    if status == 0u {
        let local = texel - params.viewport.xy;
        let source = (local.y * params.extents.x + local.x) * channel.x;
        let marker = producer_words[source];
        if marker == 0u {
            status = 2u;
        } else if marker == 1u && channel.w == 1u {
            status = 5u;
        } else if channel.z == 6u && producer_words[source + channel.y + 1u] == 0u {
            status = 7u;
        } else {
            for (var k = 1u; k < channel.z; k++) {
                samples[output + k] = producer_words[source + channel.y + k - 1u];
            }
        }
    }
    samples[output] = status;
}

fn view_point(texel: vec2<u32>, depth: f32) -> vec3f {
    let homogeneous = params.clip_to_view * vec4(depth_ndc(texel), depth, 1.0);
    return homogeneous.xyz / homogeneous.w;
}

fn terrain_hit(value: vec4f) -> bool {
    return select(value.a, value.r, channel.y != 0u) > 0.0;
}

fn start_terrain_sample(texel: vec2u, depth: f32, output: u32) -> bool {
    // When the deferred compute ran first, retain its result at every pixel
    // outside this forwarded draw, including its precise failure reason.
    if channel.x == 0u {
        samples[output] = select(1u, 2u, depth > 0.0);
    }
    if depth <= 0.0 || !terrain_hit(textureLoad(float_source, texel, 0)) { return false; }
    if aperture_covers_placement(texel, depth) {
        samples[output] = 4u;
        return false;
    }
    return true;
}

fn store_vector(output: u32, status: u32, value: vec3f) {
    samples[output] = status;
    let bits = bitcast<vec3u>(value);
    samples[output + 1u] = bits.x;
    samples[output + 2u] = bits.y;
    samples[output + 3u] = bits.z;
}

@compute @workgroup_size(8, 8)
fn terrain_channel(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= params.viewport.zw) { return; }
    let texel = depth_pixel(id.xy);
    let output = index(id.xy) * 4u;
    if start_terrain_sample(texel, textureLoad(main_depth, texel, 0), output) {
        store_vector(output, 8u, textureLoad(float_source, texel, 0).xyz);
    }
}

fn depth_normal(texel: vec2u, depth: f32, output: u32, terrain: bool) {
    let neighbors = depth_neighbors(texel);
    let point = view_point(texel, depth);
    var edges: array<vec3f, 4>;
    for (var j = 0u; j < 4u; j++) {
        edges[j] = view_point(neighbors[j], textureLoad(main_depth, neighbors[j], 0)) - point;
    }
    let length2 = vec4f(dot(edges[0], edges[0]), dot(edges[1], edges[1]),
                        dot(edges[2], edges[2]), dot(edges[3], edges[3]));
    // An extreme mismatch between opposite steps is characteristic of a depth
    // discontinuity. Check independent half-neighborhood normals as well.
    let plus = length2.xz;
    let minus = length2.yw;
    if !all(min(plus, minus) > vec2f(0)) ||
        any(max(plus, minus) > 16.0 * min(plus, minus)) { return; }
    let first = normalize(cross(edges[2], edges[0]));
    let second = normalize(cross(edges[3], edges[1]));
    if !(dot(first, second) >= 0.995) { return; }
    let toward_eye = select(-point, vec3f(0, 0, 1), params.color_space.y != 0u);
    let n = select(-first, first, dot(first, toward_eye) >= 0.0);
    let world = normalize((params.world_from_view * vec4(n, 0.0)).xyz);
    store_vector(output, select(0u, 8u, terrain), world);
}

fn is_interior(texel: vec2u) -> bool {
    let local = texel - params.viewport.xy;
    return all(local > vec2u(0)) && all(local + 1u < params.extents.xy);
}

fn depth_neighbors(texel: vec2u) -> array<vec2u, 4> {
    return array(texel + vec2u(1, 0), texel - vec2u(1, 0),
                 texel + vec2u(0, 1), texel - vec2u(0, 1));
}

@compute @workgroup_size(8, 8)
fn geometric_normal(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= params.viewport.zw) { return; }
    let texel = depth_pixel(id.xy);
    let output = index(id.xy) * 4u;
    let depth = textureLoad(main_depth, texel, 0);
    let coverage = deferred_coverage(texel, depth);
    samples[output] = coverage;
    if coverage != 0u { return; }
    samples[output] = 6u;
    if !is_interior(texel) { return; }
    let pass_id = textureLoad(uint_source, texel, 0).x;
    let neighbors = depth_neighbors(texel);
    for (var j = 0u; j < 4u; j++) {
        let at = neighbors[j];
        if deferred_coverage(at, textureLoad(main_depth, at, 0)) != 0u ||
           textureLoad(uint_source, at, 0).x != pass_id { return; }
    }
    depth_normal(texel, depth, output, false);
}

@compute @workgroup_size(8, 8)
fn terrain_geometric_normal(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= params.viewport.zw) { return; }
    let texel = depth_pixel(id.xy);
    let output = index(id.xy) * 4u;
    let depth = textureLoad(main_depth, texel, 0);
    if !start_terrain_sample(texel, depth, output) { return; }
    samples[output] = 6u;
    if !is_interior(texel) { return; }
    let neighbors = depth_neighbors(texel);
    for (var j = 0u; j < 4u; j++) {
        let at = neighbors[j];
        let z = textureLoad(main_depth, at, 0);
        if z <= 0.0 || !terrain_hit(textureLoad(float_source, at, 0)) ||
           aperture_covers_placement(at, z) { return; }
    }
    depth_normal(texel, depth, output, true);
}

@compute @workgroup_size(8, 8)
fn geometry_scalar(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= params.viewport.zw) { return; }
    let value = textureLoad(float_source, vec2<i32>(depth_pixel(id.xy)), 0);
    samples[index(id.xy)] = bitcast<u32>(value.x);
}

@compute @workgroup_size(8, 8)
fn geometry_scalar_tag(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= params.viewport.zw) { return; }
    let value = textureLoad(float_source, vec2<i32>(depth_pixel(id.xy)), 0);
    let at = 2u * index(id.xy);
    samples[at] = bitcast<u32>(value.x);
    samples[at + 1u] = bitcast<u32>(value.w);
}

@compute @workgroup_size(8, 8)
fn geometry_vector(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= params.viewport.zw) { return; }
    let value = bitcast<vec4<u32>>(textureLoad(float_source, vec2<i32>(depth_pixel(id.xy)), 0));
    let at = 4u * index(id.xy);
    samples[at] = value.x;
    samples[at + 1u] = value.y;
    samples[at + 2u] = value.z;
    samples[at + 3u] = value.w;
}


@group(0) @binding(8) var geometry_coverage: texture_2d<f32>;

@compute @workgroup_size(8, 8)
fn geometry_color(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= params.viewport.zw) { return; }
    let texel = vec2<i32>(depth_pixel(id.xy));
    let value = bitcast<vec4<u32>>(textureLoad(float_source, texel, 0));
    let covered = textureLoad(geometry_coverage, texel, 0).x;
    let at = 5u * index(id.xy);
    samples[at] = value.x;
    samples[at + 1u] = value.y;
    samples[at + 2u] = value.z;
    samples[at + 3u] = value.w;
    samples[at + 4u] = bitcast<u32>(select(covered, -2.0, covered == 0.0));
}

// Producer textures have their own aspect ratio and projection. Fit the full
// attachment into the diagnostic viewport without stretching or eye offsets.
fn producer_pixel(pixel: vec2u, source: vec2u) -> vec2u {
    let viewport = vec2f(params.viewport.zw);
    let extent = vec2f(source);
    let scale = min(viewport.x / extent.x, viewport.y / extent.y);
    let fitted = extent * scale;
    let uv = (vec2f(pixel) + 0.5 - (viewport - fitted) * 0.5) / fitted;
    if any(uv < vec2f(0.0)) || any(uv >= vec2f(1.0)) {
        return source;
    }
    return min(vec2u(uv * extent), source - vec2u(1u));
}

@compute @workgroup_size(8, 8)
fn caster_depth(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= params.viewport.zw) { return; }
    let size = textureDimensions(main_depth);
    let pixel = producer_pixel(id.xy, size);
    var depth = 0.0;
    if all(pixel < size) {
        depth = textureLoad(main_depth, pixel, 0);
    }
    samples[index(id.xy)] = bitcast<u32>(depth);
}

@compute @workgroup_size(8, 8)
fn reflection_export(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= params.viewport.zw) { return; }
    let size = textureDimensions(float_source);
    let pixel = producer_pixel(id.xy, size);
    var value = vec4f(0.0);
    if all(pixel < size) {
        value = textureLoad(float_source, pixel, 0);
    }
    let words = bitcast<vec4u>(value);
    let output = 4u * index(id.xy);
    samples[output] = words.x;
    samples[output + 1u] = words.y;
    samples[output + 2u] = words.z;
    samples[output + 3u] = words.w;
}
