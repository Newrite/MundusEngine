import bevy_render::view::View;

@group(0) @binding(0) var<uniform> optics: View;
@group(1) @binding(0) var albedo: texture_2d<f32>;
@group(1) @binding(1) var albedo_sampler: sampler;
@group(1) @binding(2) var<uniform> alpha_cutoff: f32;

struct DonorVertex {
    @builtin(position) position: vec4<f32>,
    @location(0) linear_depth: f32,
    @location(1) illumination: vec3<f32>,
    @location(2) uv: vec2<f32>,
};

@vertex
fn vertex(
    @location(0) position: vec3<f32>,
    @location(1) illumination: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) world_x: vec4<f32>,
    @location(4) world_y: vec4<f32>,
    @location(5) world_z: vec4<f32>,
    @location(6) illumination_scale: vec4<f32>,
) -> DonorVertex {
    let local = vec4(position, 1.0);
    let world = vec4(dot(world_x, local), dot(world_y, local), dot(world_z, local), 1.0);
    return DonorVertex(
        optics.clip_from_world * world,
        -(optics.view_from_world * world).z,
        illumination * illumination_scale.rgb,
        uv,
    );
}

@fragment
fn fragment(input: DonorVertex) -> @location(0) vec4<f32> {
    let base = textureSample(albedo, albedo_sampler, input.uv);
    if base.a < alpha_cutoff || !(input.linear_depth > 0.0 && input.linear_depth <= 65504.0) {
        discard;
    }
    return vec4(base.rgb * input.illumination * optics.exposure, input.linear_depth);
}
