@group(0) @binding(0) var reference: texture_depth_2d;
@group(0) @binding(1) var compacted: texture_depth_2d;
@group(0) @binding(2) var opaque: texture_depth_2d;
@group(0) @binding(3) var chunked: texture_depth_2d;
@group(0) @binding(4) var streamed_tail: texture_depth_2d;
@group(0) @binding(5) var<storage, read_write> words: array<u32>;

@compute @workgroup_size(8, 8)
fn compare(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(reference);
    if any(id.xy >= size) { return; }
    let at = vec2<i32>(id.xy);
    let stock_depth = textureLoad(reference, at, 0);
    let stock = bitcast<u32>(stock_depth);
    let rendered = bitcast<u32>(textureLoad(compacted, at, 0));
    let opaque_only = bitcast<u32>(textureLoad(opaque, at, 0));
    let accumulated = bitcast<u32>(textureLoad(chunked, at, 0));
    let tail = textureLoad(streamed_tail, at, 0);
    words[id.y * size.x + id.x] =
        u32(stock != rendered) | (u32(stock != opaque_only) << 1u) |
        (u32(stock != 0u) << 2u) | (u32(stock != accumulated) << 3u) |
        (u32(stock_depth > tail) << 4u) | (u32(tail > stock_depth) << 5u) |
        (u32(stock_depth > 0.0 && tail == 0.0) << 6u) |
        (u32(tail > 0.0 && stock_depth == 0.0) << 7u) |
        (u32(stock != bitcast<u32>(tail)) << 8u);
}
