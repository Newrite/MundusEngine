enable wgpu_ray_query;

@group(0) @binding(0) var scene: acceleration_structure;
@group(0) @binding(1) var atlas: texture_storage_3d<rgba16float, write>;
@group(0) @binding(2) var<uniform> ready_columns: u32;

// One deterministic quadrature direction towards a broad, off-camera luminous
// triangle. Each probe writes the six cosine-projected ambient-cube lobes.
// This fixture measures transport and raster lookup, not angular convergence.
@compute @workgroup_size(2, 2, 2)
fn update(@builtin(global_invocation_id) id: vec3u) {
    let n = textureDimensions(atlas) / vec3u(1, 2, 3);
    let p = ((vec3f(id) + 0.5) / vec3f(n) - 0.5) * vec3f(3.0, 3.0, 0.4);
    let direction = normalize(vec3f(1.0, 0.0, 0.6));
    var query: ray_query;
    rayQueryInitialize(&query, scene, RayDesc(0u, 0xffu, 0.001, 10.0, p, direction));
    while rayQueryProceed(&query) {}
    let hit = rayQueryGetCommittedIntersection(&query);
    let hit_emitter = hit.kind != RAY_QUERY_INTERSECTION_NONE && hit.instance_custom_data == 1u;
    let radiance = select(vec3f(0.0), vec3f(2.0, 0.0, 0.0), hit_emitter);
    for (var axis = 0u; axis < 3u; axis++) {
        for (var sign = 0u; sign < 2u; sign++) {
            let cosine = max(0.0, direction[axis] * select(1.0, -1.0, sign == 1u));
            let texel = id + vec3u(0, sign * n.y, axis * n.z);
            let coverage = select(0.0, 1.0, id.x < ready_columns);
            textureStore(atlas, texel, vec4f(radiance * cosine * coverage, coverage));
        }
    }
}
