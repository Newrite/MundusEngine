struct Display {
    encoding: u32,
    stride: u32,
    near: f32,
    far: f32,
    exposure: f32,
}

@group(0) @binding(9) var<uniform> display: Display;
@group(0) @binding(10) var image: texture_storage_2d<rgba8unorm, write>;

fn checkerboard(pixel: vec2u) -> vec3f {
    let square = pixel / 8u;
    return select(vec3f(34, 48, 59), vec3f(27, 38, 48), (square.x + square.y) % 2u == 0u) / 255.0;
}

fn gray(value: f32) -> vec3f {
    return vec3f(clamp(value, 0.0, 1.0));
}

// A physical output cell selects the center texel, choosing the lower
// texel when its center lands exactly on a source-pixel boundary.
fn display_source(pixel: vec2u, size: vec2u) -> vec2u {
    return ((2u * pixel + 1u) * params.viewport.zw - 1u) / (2u * size);
}

fn depth_rgb(pixel: vec2u, metres: f32) -> vec3f {
    if metres == 0.0 { return checkerboard(pixel); }
    return gray(1.0 - (metres - display.near) / (display.far - display.near));
}

fn placement_rgb(pixel: vec2u, sample: vec2u) -> vec3f {
    let association = sample.y;
    if association == 3u || association == 4u { return vec3f(0.35, 0.37, 0.40); }
    if association == 2u { return vec3f(0.50, 0.37, 0.17); }
    if association != 1u { return checkerboard(pixel); }
    let mixed = sample.x * 0x9e3779b9u;
    let value = mixed ^ ((mixed >> 17u) | (mixed << 15u));
    let rgb = (vec3u(value, value >> 8u, value >> 16u) & vec3u(255u)) / 2u + 96u;
    return vec3f(rgb) / 255.0;
}

@compute @workgroup_size(8, 8)
fn display_final(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(image);
    if any(id.xy >= size) { return; }
    let srgb_color = final_sample(display_source(id.xy, size)).rgb;
    var rgb = srgb_color;
    if display.encoding == 13u {
        rgb = gray(dot(srgb_color, vec3f(0.2126, 0.7152, 0.0722)) * 0.68 + 0.06);
    }
    textureStore(image, id.xy, vec4f(rgb, 1.0));
}

@compute @workgroup_size(8, 8)
fn display_depth(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(image);
    if any(id.xy >= size) { return; }
    let pixel = display_source(id.xy, size);
    textureStore(image, id.xy, vec4f(depth_rgb(pixel, depth_sample(pixel)), 1.0));
}

@compute @workgroup_size(8, 8)
fn display_id(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(image);
    if any(id.xy >= size) { return; }
    let pixel = display_source(id.xy, size);
    textureStore(image, id.xy, vec4f(placement_rgb(pixel, id_sample(pixel)), 1.0));
}

fn diagnostic_rgb(pixel: vec2u, size: vec2u) -> vec3f {
    let start = (pixel.y * size.x + pixel.x) * display.stride;
    let first = samples[start];
    let x = bitcast<f32>(first);
    switch display.encoding {
        case 3u: { // Resolved AO on surfaces; the clear-depth resolve's neutral is metadata.
            if samples[start + 1u] != 0u { return checkerboard(pixel); }
            return gray(x);
        }
        case 9u, 10u, 11u: { // Wireframe, vertex color, triangle density
            let tag = bitcast<f32>(samples[start + display.stride - 1u]);
            if tag == -2.0 { return checkerboard(pixel); }
            if tag == -1.0 { return vec3f(69, 46, 63) / 255.0; }
            if display.encoding == 9u { return gray(x); }
            if display.encoding == 10u {
                return srgb(vec3f(x, bitcast<f32>(samples[start + 1u]), bitcast<f32>(samples[start + 2u])));
            }
            if !(x > 0.0 && x <= 3.402823e38) { return checkerboard(pixel); }
            return gray(log2(1.0 + 65536.0 * x) / log2(1.0 + 65536.0 * display.far));
        }
        case 12u: { return gray(log2(1.0 + f32(u32(x))) / log2(1.0 + display.far)); } // Overdraw
        case 14u: { // Caster depth
            if !(x > 0.0 && x <= 1.0) { return checkerboard(pixel); }
            return gray(0.16 + 0.84 * x);
        }
        case 15u: { // Actual mirror or main-eye water donor export
            let rgb = vec3f(x, bitcast<f32>(samples[start + 1u]), bitcast<f32>(samples[start + 2u]));
            let depth = bitcast<f32>(samples[start + 3u]);
            if !(depth > 0.0 && depth <= 65504.0) || !all(abs(rgb) <= vec3f(65504.0)) {
                return checkerboard(pixel);
            }
            let hdr = max(vec3f(0.0), rgb);
            return srgb(hdr / (vec3f(1.0) + hdr));
        }
        default: { // Zero names deferred coverage; eight names the terrain producer.
            if first != 0u && first != 8u { return checkerboard(pixel); }
            let f = bitcast<f32>(samples[start + 1u]);
            if !(abs(f) <= 3.402823e38) { return checkerboard(pixel); }
            if display.encoding == 7u { return gray(f); } // Deferred scalars
            if display.encoding == 8u { // Shadow visibility
                let source = samples[start + 2u];
                if source == 0u || source > 3u || !(abs(bitcast<f32>(samples[start + 5u])) <= 3.402823e38) {
                    return checkerboard(pixel);
                }
                return gray(f);
            }
            let rgb = vec3f(f, bitcast<f32>(samples[start + 2u]), bitcast<f32>(samples[start + 3u]));
            if !all(abs(rgb) <= vec3f(3.402823e38)) { return checkerboard(pixel); }
            if display.encoding == 5u { return clamp(fma(rgb, vec3f(0.5), vec3f(0.5)), vec3f(0), vec3f(1)); }
            if display.encoding == 6u {
                let exposure = max(vec3f(0.0), rgb) * display.exposure;
                return srgb(exposure / (vec3f(1.0) + exposure));
            }
            return srgb(rgb); // Base color
        }
    }
}

@compute @workgroup_size(8, 8)
fn display_preview(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(image);
    if any(id.xy >= size) { return; }
    textureStore(image, id.xy, vec4f(diagnostic_rgb(display_source(id.xy, size), params.viewport.zw), 1.0));
}
