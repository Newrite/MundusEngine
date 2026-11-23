struct SparseTaps {
    count: atomic<u32>,
    draw_samples_lo: u32,
    draw_samples_hi: u32,
    reserved: u32,
    records: array<vec4<u32>>,
}

@group(0) @binding(0) var routes: texture_2d<u32>;
@group(0) @binding(1) var texels: texture_2d<u32>;
@group(0) @binding(2) var<storage, read_write> result: SparseTaps;

@compute @workgroup_size(8, 8)
fn compact(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(routes);
    if any(id.xy >= size) { return; }
    let route = textureLoad(routes, vec2<i32>(id.xy), 0);
    if (route.w & 1u) == 0u { return; }
    let slot = atomicAdd(&result.count, 1u);
    if slot >= arrayLength(&result.records) / 3u { return; }
    result.records[slot * 3u] = vec4(id.xy, 0u, 0u);
    result.records[slot * 3u + 1u] = route;
    result.records[slot * 3u + 2u] = textureLoad(texels, vec2<i32>(id.xy), 0);
}
