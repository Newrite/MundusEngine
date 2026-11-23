//! A perspective surface normal from the native reversed-depth prepass.

import bevy_render::view::View;

fn depth_slope(center: f32, negative: f32, positive: f32, inside: vec2<bool>) -> f32 {
    let backward = center - negative;
    let forward = positive - center;
    let valid = vec2(inside.x && negative > 0.0, inside.y && positive > 0.0);
    // Reciprocal depth is affine across a projected plane. Keep consistent
    // steep gradients, and select the nearer side at a depth discontinuity.
    let tolerance = center * 0.0001 + 0.1 * max(abs(backward), abs(forward));
    if all(valid) && abs(backward - forward) <= tolerance {
        return 0.5 * (backward + forward);
    }
    let use_backward = valid.x && (!valid.y || abs(backward) < abs(forward));
    let gradient = select(forward, backward, use_backward);
    return select(0.0, gradient, any(valid) && abs(gradient) <= 0.04 * center);
}

fn geometric_normal(
    depth: texture_depth_2d,
    point_sampler: sampler,
    pixel: vec2<i32>,
    view: View,
) -> vec3<f32> {
    let size = vec2<f32>(textureDimensions(depth));
    let gather_uv = (vec2<f32>(pixel) + view.viewport.xy) / size;
    let upper_left = textureGather(depth, point_sampler, gather_uv);
    let lower_right = textureGather(depth, point_sampler, gather_uv, vec2<i32>(1));
    let center = upper_left.y;
    let within_negative = pixel > vec2<i32>(0);
    let within_positive = pixel + vec2<i32>(1) < vec2<i32>(view.viewport.zw);
    let slopes = vec2(
        depth_slope(center, upper_left.x, lower_right.z, vec2(within_negative.x, within_positive.x)),
        depth_slope(center, upper_left.z, lower_right.x, vec2(within_negative.y, within_positive.y)),
    );
    let clip_gradient = slopes * view.viewport.zw * vec2(0.5, -0.5);
    let projection = view.clip_from_view;
    let ndc = (vec2<f32>(pixel) + 0.5) / view.viewport.zw * vec2(2.0, -2.0) + vec2(-1.0, 1.0);
    // For a perspective matrix, (depth + projection[2].z) is proportional
    // to inverse view distance. Include the off-axis shift in the plane.
    let plane_z = center + projection[2].z - dot(ndc + projection[2].xy, clip_gradient);
    let geometric = normalize(vec3(
        -vec2(projection[0].x, projection[1].y) * clip_gradient, plane_z,
    ));
    let world_normal = (view.world_from_view * vec4(geometric, 0.0)).xyz;
    // Keep the RGB10 normal precision shared by the packed guides and their
    // exact readback. The original visibility and depth formats are untouched.
    return round(saturate(world_normal * 0.5 + 0.5) * 1023.0) / 1023.0;
}
