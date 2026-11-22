import package::render::mesh_view_bindings::view;

@group(1) @binding(0) var opaque_depth: texture_depth_2d;
@group(1) @binding(1) var fog_medium: texture_2d<f32>;
@group(1) @binding(2) var fog_near_depth: texture_2d<f32>;

fn depth_weight(full_depth: f32, tap_depth: f32) -> f32 {
    if (full_depth == 0.0) {
        return f32(tap_depth == 0.0);
    }
    if (tap_depth < full_depth) {
        return 0.0;
    }

    // Perspective reverse-Z is proportional to inverse view depth. Fade
    // rejected nearer taps over a 5% depth ratio. R32F stores the original
    // opaque sample without moving the one-sided rejection threshold.
    return clamp(1.0 - (tap_depth - full_depth) / (0.05 * full_depth), 0.0, 1.0);
}

@fragment
fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let pixel = position.xy - view.main_pass_viewport.xy;
    let scene_depth = textureLoad(opaque_depth, vec2<i32>(position.xy), 0);
    @if(SUN_QUARTER_RESOLUTION)
    let tile_width = 4;
    @else
    let tile_width = 2;
    let sample_pos = pixel / f32(tile_width) - vec2(0.5);
    let base = vec2<i32>(floor(sample_pos));
    let fraction = fract(sample_pos);
    let last_tile = vec2<i32>(textureDimensions(fog_medium)) - vec2(1);
    var sum = vec4(0.0);
    var total_weight = 0.0;

    for (var y = 0; y < 2; y += 1) {
        for (var x = 0; x < 2; x += 1) {
            let offset = vec2(x, y);
            let tile = clamp(base + offset, vec2(0), last_tile);
            let bilinear = select(vec2(1.0) - fraction, fraction, offset != vec2(0));
            let near_depth = textureLoad(fog_near_depth, tile, 0).r;
            let weight = bilinear.x * bilinear.y * depth_weight(scene_depth, near_depth);
            if (weight > 0.0) {
                sum += textureLoad(fog_medium, tile, 0) * weight;
                total_weight += weight;
            }
        }
    }

    var medium: vec4<f32>;
    if (total_weight > 0.0) {
        medium = sum / total_weight;
    } else {
        // The tile containing this pixel always marched up to its own nearest
        // depth. A thin occluder may shorten the adjacent background ray.
        let home_tile = vec2<i32>(pixel) / tile_width;
        medium = textureLoad(fog_medium, home_tile, 0);
    }
    return vec4(medium.rgb, 1.0 - clamp(medium.a, 0.0, 1.0));
}
