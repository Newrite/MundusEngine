// A GPU neighborhood owner encodes only the source offset from the covered
// pixel. The integer ordering resolves distance, then row-major ties. Zero
// means no vertex reaches this pixel. Keep the radius in sync with geometry.rs.
const point_radius: i32 = 3;
const point_key_limit: u32 = 640u;

@group(0) @binding(11) var<storage, read_write> point_owners: array<atomic<u32>>;
@group(0) @binding(12) var<storage, read_write> point_count: atomic<u32>;
var<workgroup> point_group_count: atomic<u32>;

fn point_value(pixel: vec2u) -> vec4f {
    return textureLoad(float_source, depth_pixel(pixel), 0);
}

fn point_valid(value: vec4f) -> bool {
    return value.a == 1.0 && all(abs(value.rgb) <= vec3f(3.402823e38)) &&
        (display.encoding != 17u || dot(value.rgb, value.rgb) > 0.0);
}

fn expansion_limit() -> u32 {
    let viewport = params.viewport.zw;
    return viewport.x * viewport.y / 49u;
}

@compute @workgroup_size(8, 8)
fn gather_points(@builtin(global_invocation_id) id: vec3u, @builtin(local_invocation_index) lane: u32) {
    if lane == 0u { atomicStore(&point_group_count, 0u); }
    workgroupBarrier();
    if all(id.xy < params.viewport.zw) {
        let value = point_value(id.xy);
        if value.a != -2.0 { atomicAdd(&point_group_count, 1u); }
        if point_valid(value) && atomicLoad(&point_count) <= expansion_limit() {
            for (var y = -point_radius; y <= point_radius; y++) {
                for (var x = -point_radius; x <= point_radius; x++) {
                    let distance = x * x + y * y;
                    if distance == 0 || distance > point_radius * point_radius { continue; }
                    let other = vec2i(id.xy) - vec2i(x, y);
                    if any(other < vec2i(0)) || any(vec2u(other) >= params.viewport.zw) { continue; }
                    let key = point_key_limit - u32(distance * 64 + (y + point_radius) * 8 + x + point_radius);
                    atomicMax(&point_owners[index(vec2u(other))], key);
                }
            }
        }
    }
    workgroupBarrier();
    if lane == 0u {
        let count = atomicLoad(&point_group_count);
        if count != 0u { atomicAdd(&point_count, count); }
    }
}

fn point_source(pixel: vec2u, expanded: bool) -> vec2u {
    if !expanded || point_valid(point_value(pixel)) { return pixel; }
    let owner = atomicLoad(&point_owners[index(pixel)]);
    if owner == 0u { return pixel; }
    let offset = (point_key_limit - owner) % 64u;
    return vec2u(vec2i(pixel) + vec2i(i32(offset % 8u), i32(offset / 8u)) - point_radius);
}

@compute @workgroup_size(8, 8)
fn display_points(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(image);
    if any(id.xy >= size) { return; }
    let expanded = atomicLoad(&point_count) <= expansion_limit();
    let pixel = display_source(id.xy, size);
    let value = point_value(point_source(pixel, expanded));
    var rgb = checkerboard(pixel);
    if point_valid(value) {
        rgb = select(vec3f(255, 197, 89) / 255.0, clamp(value.rgb * 0.5 + 0.5, vec3f(0), vec3f(1)), display.encoding == 17u);
    }
    textureStore(image, id.xy, vec4f(rgb, 1.0));
    if all(id.xy == vec2u(0)) && params.probe.z != 0u {
        let source = point_source(params.probe.xy, expanded);
        let raw = bitcast<vec4u>(point_value(source));
        samples[0] = raw.x;
        samples[1] = raw.y;
        samples[2] = raw.z;
        samples[3] = raw.w;
        samples[4] = source.x;
        samples[5] = source.y;
    }
}
