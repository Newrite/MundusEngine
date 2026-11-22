struct TileEntry {
    layer: vec4<i32>,
    clip_from_world: mat4x4<f32>,
}

struct ReceiverTable {
    grid_x: vec4<f32>,
    grid_y: vec4<f32>,
    rectangle: vec4<i32>,
    selection: vec4<u32>,
    tile: array<TileEntry>,
}

struct TileVisibility {
    visible: f32,
    valid: u32,
}

@group(0) @binding(39) var<storage, read> sun_tiles: ReceiverTable;
@group(0) @binding(40) var sun_depth: texture_depth_2d_array;
@group(0) @binding(41) var sun_overlay: texture_depth_2d_array;

fn selected(light: u32, cascade: u32) -> bool {
    return light == sun_tiles.selection.x && (sun_tiles.selection.y & (1u << cascade)) != 0u;
}

// The receiver has applied the desired bias before dispatching this world tap.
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
    let dims = textureDimensions(sun_depth);
    let pixel = min(vec2<u32>(uv * vec2<f32>(dims)), dims - vec2(1u));
    let stored_depth = textureLoad(sun_depth, vec2<i32>(pixel), entry.layer.x, 0);
    return TileVisibility(f32(clip.z >= stored_depth), 1u);
}

// Both inputs use one binary nearest comparison at the same physical tap.
// Combining them before weighting preserves the union of distinct blockers.
fn composed_tap(world: vec3<f32>, overlay_pixel: vec2<i32>, layer: i32, overlay_depth: f32) -> TileVisibility {
    let rigid = sample_static_sun(world);
    if rigid.valid == 0u {
        return rigid;
    }
    let stored = textureLoad(sun_overlay, overlay_pixel, layer, 0);
    return TileVisibility(rigid.visible * f32(overlay_depth >= stored), 1u);
}

fn overlay_size() -> vec2<u32> {
    return textureDimensions(sun_overlay);
}
