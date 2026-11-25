import bevy_render::view::View;

@group(0) @binding(0) var<uniform> view: View;

@vertex
fn vertex(@location(0) position: vec3<f32>) -> @builtin(position) vec4<f32> {
    return view.clip_from_world * vec4<f32>(position, 1.0);
}
