enable wgpu_ray_query;

struct ViewPrefix {
    clip: mat4x4f,
    unjittered: mat4x4f,
    world_from_clip: mat4x4f,
}
struct Parameters {
    viewport: vec4u,
    rect: vec4u,
    sun: vec4f,
    lo: vec4f,
    hi: vec4f,
    world_lo: vec4f,
    world_hi: vec4f,
    unknown_count: u32,
}
struct Surface {
    color: vec3f,
    kind: u32,
    first_face: u32,
    cutoff: f32,
    pad: vec2u,
}
struct Bounds { lo: vec4f, hi: vec4f }
struct Receipts { rect: vec4u, sun: vec4f, depth_and_visible: array<u32> }

@group(0) @binding(0) var scene: acceleration_structure;
@group(0) @binding(1) var<storage, read> surfaces: array<Surface>;
@group(0) @binding(2) var<storage, read> normals: array<vec4f>;
@group(0) @binding(3) var<storage, read> unknowns: array<Bounds>;
@group(0) @binding(4) var depth: texture_depth_2d;
@group(0) @binding(5) var<uniform> view: ViewPrefix;
@group(0) @binding(6) var<uniform> params: Parameters;
@group(0) @binding(7) var<storage, read_write> result: Receipts;

fn interval(point: vec3f, direction: vec3f, lo: vec3f, hi: vec3f) -> vec2f {
    var t = vec2f(0.0, 3.4028234e38);
    for (var i = 0u; i < 3u; i++) {
        if direction[i] == 0.0 {
            if point[i] < lo[i] || point[i] > hi[i] {
                return vec2f(1.0, -1.0);
            }
        } else {
            let a = (lo[i] - point[i]) / direction[i];
            let b = (hi[i] - point[i]) / direction[i];
            t = vec2f(max(t.x, min(a, b)), min(t.y, max(a, b)));
        }
    }
    return t;
}

// Trace from the sunward boundary so the hit's winding agrees with the
// supported single-sided raster shadow pipeline.
fn segment(world: vec3f, depth_bits: u32) -> u32 {
    if any(world < params.lo.xyz) || any(world > params.hi.xyz) {
        return 0u;
    }
    let sun = params.sun.xyz;
    let end = interval(world, sun, params.lo.xyz, params.hi.xyz).y;
    let magnitude = max(max(abs(world.x), abs(world.y)), abs(world.z));
    let ray_bias = max(0.001, 8.0 * 1.1920929e-7 * magnitude);
    if end <= ray_bias {
        return 0u;
    }
    for (var i = 0u; i < params.unknown_count; i++) {
        let bounds = unknowns[i];
        let t = interval(world, sun, bounds.lo.xyz, bounds.hi.xyz);
        if t.x <= t.y && t.x <= end {
            return 0u;
        }
    }
    var query: ray_query;
    let ray = RayDesc(0u, 0xffu, 0.0, end - ray_bias, world + end * sun, -sun);
    rayQueryInitialize(&query, scene, ray);
    var unhandled = false;
    while rayQueryProceed(&query) {
        unhandled = true;
    }
    if unhandled {
        return 0u;
    }
    let hit = rayQueryGetCommittedIntersection(&query);
    if hit.kind == RAY_QUERY_INTERSECTION_NONE {
        let room_exit = interval(world, sun, params.world_lo.xyz, params.world_hi.xyz).y;
        // A clear sun requires coverage all the way to the authored room boundary.
        return select(0u, depth_bits, end >= room_exit);
    }
    let surface = surfaces[hit.instance_custom_data];
    if surface.kind != 0u && surface.kind != 1u && surface.kind != 4u {
        return 0u;
    }
    let normal = normals[surface.first_face + hit.primitive_index].xyz;
    let face = hit.object_to_world * vec4f(normal, 0.0);
    if dot(face, sun) <= 0.0 {
        return 0u;
    }
    return depth_bits | 0x80000000u;
}

@compute @workgroup_size(8, 8)
fn trace(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= params.rect.zw) {
        return;
    }
    if all(id.xy == vec2u(0u)) {
        result.rect = params.rect;
        result.sun = params.sun;
    }
    let pixel = params.rect.xy + id.xy;
    let z = textureLoad(depth, vec2i(pixel), 0);
    var receipt = 0u;
    if z > 0.0 && z <= 1.0 {
        let uv = (vec2f(pixel - params.viewport.xy) + 0.5) / vec2f(params.viewport.zw);
        let ndc = uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
        let world = view.world_from_clip * vec4f(ndc, z, 1.0);
        if abs(world.w) > 1e-12 {
            receipt = segment(world.xyz / world.w, bitcast<u32>(z));
        }
    }
    result.depth_and_visible[id.y * params.rect.z + id.x] = receipt;
}
