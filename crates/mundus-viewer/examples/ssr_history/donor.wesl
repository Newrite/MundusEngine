import bevy_pbr::render::mesh_view_bindings::view;

@fragment
fn fragment(@builtin(position) pixel: vec4<f32>) -> @location(0) vec4<f32> {
    // Each half-resolution sample alternates between two known radiances.
    let high = ((u32(pixel.x) ^ view.frame_count) & 1u) != 0u;
    return vec4(select(0.25, 1.0, high), 0.0, 0.0, 1.0);
}
