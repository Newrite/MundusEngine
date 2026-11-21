@group(0) @binding(0) var depth: texture_depth_2d;
@group(0) @binding(1) var<storage, read_write> tiles: array<f32>;
var<workgroup> samples: array<f32,64>;

@compute @workgroup_size(8,8)
fn main(@builtin(global_invocation_id) id: vec3<u32>, @builtin(workgroup_id) tile: vec3<u32>,
        @builtin(local_invocation_index) lane: u32) {
    let size = textureDimensions(depth);
    // Replicate the last pixel on partial tiles. The coverage query only ever
    // addresses the original rectangle.
    let pixel = min(id.xy, size - vec2<u32>(1));
    samples[lane] = textureLoad(depth, vec2<i32>(pixel), 0);
    workgroupBarrier();
    for (var stride = 32u; stride != 0u; stride >>= 1u) {
        if lane < stride { samples[lane] = min(samples[lane], samples[lane + stride]); }
        workgroupBarrier();
    }
    if lane == 0u { tiles[tile.y * ((size.x+7u)/8u) + tile.x] = samples[0]; }
}
