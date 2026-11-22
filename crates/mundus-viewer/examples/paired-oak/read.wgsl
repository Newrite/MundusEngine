@group(0) @binding(0) var depths: texture_depth_2d;
@group(0) @binding(1) var normals: texture_2d<f32>;
@group(0) @binding(2) var motion: texture_2d<f32>;
@group(0) @binding(3) var deferred: texture_2d<u32>;
@group(0) @binding(4) var color: texture_2d<f32>;
@group(0) @binding(5) var light_id: texture_2d<u32>;
struct Pixel {
    gbuffer: vec4<u32>,
    normal: vec4<u32>,
    depth_motion_id: vec4<u32>,
    color: vec4<u32>,
};
@group(0) @binding(6) var<storage,read_write> dest: array<Pixel>;
@compute @workgroup_size(8,8)
fn capture(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(deferred);
    if any(id.xy >= size) { return; }
    let p = vec2<i32>(id.xy);
    dest[id.x+id.y*size.x] = Pixel(textureLoad(deferred,p,0),
        bitcast<vec4<u32>>(textureLoad(normals,p,0)),
        vec4<u32>(bitcast<u32>(textureLoad(depths,p,0)),bitcast<vec2<u32>>(textureLoad(motion,p,0).xy),textureLoad(light_id,p,0).x),
        bitcast<vec4<u32>>(textureLoad(color,p,0)));
}
