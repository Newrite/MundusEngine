@group(0) @binding(0) var atlas: texture_storage_3d<rgba16float, write>;

@compute @workgroup_size(4, 4, 4)
fn retire(@builtin(global_invocation_id) p: vec3<u32>) {
    if all(p < textureDimensions(atlas)) {
        // Signed whole-volume marker. All authored, live coverage is in [0, 1].
        textureStore(atlas, p, vec4<f32>(0.0, 0.0, 0.0, -1.0));
    }
}

// Initial coverage alpha zero keeps the environment diffuse available until publication.
@compute @workgroup_size(4, 4, 4)
fn initialize(@builtin(global_invocation_id) p: vec3<u32>) {
    if all(p < textureDimensions(atlas)) {
        textureStore(atlas, p, vec4<f32>(0.0));
    }
}
