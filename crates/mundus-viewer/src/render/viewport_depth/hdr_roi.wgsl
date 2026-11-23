struct Region { origin: vec2<u32>, size: vec2<u32> }
@group(0) @binding(0) var scene_color: texture_2d<f32>;
@group(0) @binding(1) var scene_depth: texture_depth_2d;
@group(0) @binding(2) var source_depth: texture_depth_2d;
@group(0) @binding(3) var<uniform> region: Region;
@group(0) @binding(4) var<storage, read_write> words: array<u32>;

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= region.size) { return; }
    let p = vec2<i32>(region.origin + id.xy);
    let i = 6 * (id.y * region.size.x + id.x);
    let rgba = bitcast<vec4<u32>>(textureLoad(scene_color, p, 0));
    words[i] = rgba.x;
    words[i + 1] = rgba.y;
    words[i + 2] = rgba.z;
    words[i + 3] = rgba.w;
    words[i + 4] = bitcast<u32>(textureLoad(scene_depth, p, 0));
    words[i + 5] = bitcast<u32>(textureLoad(source_depth, p, 0));
}
