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

struct Cascade {
    world_from_clip: mat4x4<f32>,
    size: vec4<u32>,
}

@group(0) @binding(0) var<uniform> cascade: Cascade;
@group(0) @binding(1) var<storage, read> tiles: ReceiverTable;
@group(0) @binding(2) var static_depth: texture_depth_2d_array;

@vertex
fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    return vec4(vec2<f32>(f32(i & 1u), f32(i >> 1u)) * 4.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fragment(@builtin(position) pixel: vec4<f32>) -> @builtin(frag_depth) f32 {
    let ndc = pixel.xy / vec2<f32>(cascade.size.xy) * vec2(2.0, -2.0) + vec2(-1.0, 1.0);
    let world = cascade.world_from_clip * vec4(ndc, 0.5, 1.0);
    let grid = floor(vec2(dot(tiles.grid_x, world), dot(tiles.grid_y, world)));
    let cell = vec2<u32>(grid - vec2<f32>(tiles.rectangle.xy));
    let entry = tiles.tile[cell.y * u32(tiles.rectangle.z) + cell.x];
    if entry.layer.x < 0 {
        return 0.0;
    }
    let tile_clip = entry.clip_from_world * world;
    let uv = tile_clip.xy * vec2(0.5, -0.5) + 0.5;
    let size = textureDimensions(static_depth);
    let static_pixel = clamp(vec2<i32>(uv * vec2<f32>(size)), vec2(0), vec2<i32>(size) - 1);
    let blocked = textureLoad(static_depth, static_pixel, entry.layer.x, 0);
    if blocked == 0.0 {
        return 0.0;
    }
    // Stock and cached depth are reverse-Z projections of the same ray.
    let slope = (entry.clip_from_world * cascade.world_from_clip[2]).z;
    return clamp(0.5 + (blocked - tile_clip.z) / slope, 0.0, 1.0);
}
