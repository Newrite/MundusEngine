struct Affine {
    x: vec4<f32>,
    y: vec4<f32>,
    z: vec4<f32>,
}

@group(0) @binding(0) var<uniform> clip_from_world: mat4x4<f32>;
@group(0) @binding(1) var<storage, read> poses: array<Affine>;
@group(0) @binding(2) var<storage, read> pose_indices: array<u32>;
@group(1) @binding(0) var<uniform> material: vec4<f32>;
@group(1) @binding(1) var alpha_image: texture_2d<f32>;
@group(1) @binding(2) var alpha_sampler: sampler;

struct Vertex {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vertex(
    @location(0) local: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @builtin(instance_index) index: u32,
) -> Vertex {
    let transform = poses[pose_indices[index]];
    let point = vec4<f32>(local, 1.0);
    let world = vec4<f32>(dot(transform.x, point), dot(transform.y, point), dot(transform.z, point), 1.0);
    return Vertex(clip_from_world * world, uv);
}

@fragment
fn masked(in: Vertex) {
    if material.x >= 0.0 && textureSample(alpha_image, alpha_sampler, in.uv).a < material.x {
        discard;
    }
}
