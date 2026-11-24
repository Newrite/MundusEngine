@group(0) @binding(0) var gbuffer: texture_2d<u32>;
@group(0) @binding(1) var depth: texture_depth_2d;
@group(0) @binding(2) var<storage, read_write> total: atomic<u32>;

// bevy_pbr::deferred::types::DEFERRED_FLAGS_ALPHA_MASK_COVERAGE_BIT
// occupies bit 4 of the flags byte in G-buffer A.
const MASK_COVERAGE: u32 = 1u << 28u;
var<workgroup> counts: array<u32, 64>;

@compute @workgroup_size(8, 8)
fn reduce(
    @builtin(global_invocation_id) position: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
) {
    let size = textureDimensions(gbuffer);
    var count = 0u;
    for (var y = 0u; y < 2u; y += 1u) {
        for (var x = 0u; x < 2u; x += 1u) {
            let pixel = position.xy * 2u + vec2<u32>(x, y);
            if all(pixel < size) {
                let coord = vec2<i32>(pixel);
                if (textureLoad(gbuffer, coord, 0).a & MASK_COVERAGE) != 0u
                    && textureLoad(depth, coord, 0) > 0.0 {
                    count += 1u;
                }
            }
        }
    }
    counts[lane] = count;
    workgroupBarrier();
    for (var offset = 32u; offset > 0u; offset /= 2u) {
        if lane < offset {
            counts[lane] += counts[lane + offset];
        }
        workgroupBarrier();
    }
    if lane == 0u && counts[0] > 0u {
        atomicAdd(&total, counts[0]);
    }
}
