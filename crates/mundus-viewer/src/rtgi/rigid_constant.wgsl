fn rigid_albedo(s:Surface,tri:u32,bary:vec2f)->vec4f {
    return vec4f(s.albedo,select(0.,1.,s.kind==0u));
}
fn record_rigid_sample(s:Surface,tri:u32,bary:vec2f,albedo:vec3f,ndl:f32,incident:vec3f) {}
fn shading_normal(s:Surface,tri:u32,bary:vec2f,face:vec3f)->vec3f {return face;}

// The ordinary opaque-only pipeline keeps hardware closest-hit traversal.
fn closest_hit(origin: vec3f, direction: vec3f, limit: f32, from_light: bool) -> SceneHit {
    var query: ray_query;
    rayQueryInitialize(&query, scene, RayDesc(0u, 0xffu, 0.001, limit, origin, direction));
    // A missing candidate handler must never turn a non-opaque candidate into clear sky.
    var unhandled = false;
    while rayQueryProceed(&query) { unhandled = true; }
    return SceneHit(rayQueryGetCommittedIntersection(&query), unhandled);
}
