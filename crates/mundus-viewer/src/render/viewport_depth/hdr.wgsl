struct Pixel { rgba: vec4<f32>, depths: vec2<f32>, padding: vec2<u32> }
struct Samples { pixels: array<vec2<u32>, 2>, results: array<Pixel, 2> }
@group(0) @binding(0) var scene_depth: texture_depth_2d;
@group(0) @binding(1) var<storage, read_write> data: Samples;
@group(0) @binding(2) var source_depth: texture_depth_2d;
@group(0) @binding(3) var scene_color: texture_2d<f32>;
@compute @workgroup_size(1)
fn receiver(@builtin(global_invocation_id) id: vec3<u32>) {
    let p = vec2<i32>(data.pixels[id.x]);
    data.results[id.x].rgba = textureLoad(scene_color, p, 0);
    data.results[id.x].depths = vec2(textureLoad(scene_depth, p, 0), textureLoad(source_depth, p, 0));
}
