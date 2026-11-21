fn rigid_albedo(s:Surface,tri:u32,bary:vec2f)->vec4f {
    return vec4f(s.albedo,select(0.,1.,s.kind==0u));
}
fn record_rigid_sample(s:Surface,tri:u32,bary:vec2f,albedo:vec3f,ndl:f32,incident:vec3f) {}
fn shading_normal(s:Surface,tri:u32,bary:vec2f,face:vec3f)->vec3f {return face;}
