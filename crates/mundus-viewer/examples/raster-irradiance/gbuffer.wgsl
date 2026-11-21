@group(0) @binding(0) var gbuffer: texture_2d<u32>;
@group(0) @binding(1) var lighting_id: texture_2d<u32>;
@group(0) @binding(2) var copied_depth: texture_depth_2d;
@group(0) @binding(3) var<storage, read_write> result: array<u32>;

@compute @workgroup_size(1)
fn main(@builtin(global_invocation_id) i: vec3<u32>) {
    let size = textureDimensions(gbuffer);
    let p = vec2<i32>(size / vec2<u32>(2u, select(2u, 4u, i.x == 1u)));
    let values = textureLoad(gbuffer, p, 0);
    let base = 6u * i.x;
    for (var k = 0u; k < 4u; k++) {
        result[base+k] = values[k];
    }
    result[base+4u] = textureLoad(lighting_id, p, 0).r;
    result[base+5u] = bitcast<u32>(textureLoad(copied_depth, p, 0));
}
