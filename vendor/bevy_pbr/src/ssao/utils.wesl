import bevy_render::maths::{PI, HALF_PI};

/// Approximates single-bounce ambient occlusion to multi-bounce ambient occlusion
/// https://blog.selfshadow.com/publications/s2016-shading-course/activision/s2016_pbs_activision_occlusion.pdf#page=78
fn ssao_multibounce(visibility: f32, base_color: vec3<f32>) -> vec3<f32> {
    let a = 2.0404 * base_color - 0.3324;
    let b = -4.7951 * base_color + 0.6417;
    let c = 2.7552 * base_color + 0.6903;
    let x = vec3<f32>(visibility);
    return max(x, ((x * a + b) * x + c) * x);
}

/// First word preserves the RGB10 normal attachment's color bits and selects
/// the native pixel in the 2×2 tile.
/// Second word holds the 24 high reversed-depth bits and an 8-bit visibility.
fn pack_half_ao_sample(encoded_normal: vec3<f32>, depth: f32, visibility: f32, offset: u32) -> vec2<u32> {
    return vec2<u32>(pack_ao_normal(encoded_normal) | (offset << 30u),
        (bitcast<u32>(depth) & 0xffffff00u) | u32(round(visibility * 255.0)));
}

fn pack_ao_normal(encoded_normal: vec3<f32>) -> u32 {
    let normal = vec3<u32>(round(encoded_normal * 1023.0));
    return normal.x | (normal.y << 10u) | (normal.z << 20u);
}

fn half_ao_sample_offset(index: u32) -> vec2<i32> {
    return vec2<i32>(i32(index & 1u), i32(index >> 1u));
}

fn unpack_half_ao_normal(bits: u32) -> vec3<f32> {
    let channels = vec3<u32>(bits, bits >> 10u, bits >> 20u) & vec3<u32>(1023u);
    return normalize(vec3<f32>(channels) * (2.0 / 1023.0) - 1.0);
}
