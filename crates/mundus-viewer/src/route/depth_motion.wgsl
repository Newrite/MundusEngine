@group(0) @binding(0) var scene: texture_depth_2d;
@group(0) @binding(1) var copied: texture_depth_2d;
@group(0) @binding(2) var motion: texture_2d<f32>;
@group(0) @binding(3) var lighting_id: texture_2d<u32>;
struct Sample { scene: f32, copied: f32, motion: vec2<f32>, id: u32, pad: u32 }
@group(0) @binding(4) var<storage, read_write> samples: array<Sample>;

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) i: vec3<u32>) {
    let size = textureDimensions(scene);
    let pixel = vec2<i32>(((2u * i.xy + 1u) * size) / vec2<u32>(64u, 48u));
    var velocity = vec2<f32>(0.0);
    var id = 0u;
    if all(textureDimensions(motion) == size) {
        velocity = textureLoad(motion, pixel, 0).xy;
    }
    if all(textureDimensions(lighting_id) == size) {
        id = textureLoad(lighting_id, pixel, 0).r;
    }
    samples[i.y * 32u + i.x] = Sample(textureLoad(scene, pixel, 0),
        textureLoad(copied, pixel, 0), velocity, id, 0u);
}
