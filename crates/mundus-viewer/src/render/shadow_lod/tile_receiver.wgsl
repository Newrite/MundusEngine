struct TileEntry {
    layer: vec4<i32>,
    clip_from_world: mat4x4<f32>,
}

struct ReceiverTable {
    grid_x: vec4<f32>,
    grid_y: vec4<f32>,
    rectangle: vec4<i32>,
    tile: array<TileEntry>,
}

struct TileVisibility {
    visible: f32,
    valid: u32,
}

@group(0) @binding(0) var<storage, read> sun_tiles: ReceiverTable;
@group(0) @binding(1) var sun_depth: texture_depth_2d_array;
@group(0) @binding(2) var sun_compare: sampler_comparison;

// The receiver has already applied the desired world-space bias to this point.
// A zero validity value requests the caller's existing shadow visibility.
fn sample_static_sun(world: vec3<f32>) -> TileVisibility {
    let point = vec4<f32>(world, 1.0);
    let grid = floor(vec2(dot(sun_tiles.grid_x, point), dot(sun_tiles.grid_y, point)));
    let offset = grid - vec2<f32>(sun_tiles.rectangle.xy);
    if !all(offset >= vec2(0.0)) || !all(offset < vec2<f32>(sun_tiles.rectangle.zw)) {
        return TileVisibility(1.0, 0u);
    }
    let cell = vec2<u32>(offset);
    let entry = sun_tiles.tile[cell.y * u32(sun_tiles.rectangle.z) + cell.x];
    if entry.layer.x == -1 {
        return TileVisibility(1.0, 1u);
    }
    let clip = entry.clip_from_world * point;
    let uv = clip.xy * vec2(0.5, -0.5) + 0.5;
    if !all(uv >= vec2(0.0)) || !all(uv <= vec2(1.0))
        || !(clip.z >= 0.0 && clip.z <= 1.0) || clip.w != 1.0 {
        return TileVisibility(1.0, 0u);
    }
    return TileVisibility(textureSampleCompareLevel(sun_depth, sun_compare, uv, entry.layer.x, clip.z), 1u);
}
