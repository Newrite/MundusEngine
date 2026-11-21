struct Corner { uv:vec2f, nxy:vec2f, nz:f32, pad:f32 }
@group(0) @binding(9) var<storage,read> corners:array<Corner>;
@group(0) @binding(10) var raster_albedo:texture_2d<f32>;
@group(0) @binding(11) var raster_sampler:sampler;
struct AlbedoEvidence {
    sampled:atomic<u32>,lit:atomic<u32>,tri:u32,pad:u32,
    bary:vec2f,uv:vec2f,albedo:vec3f,cosine:f32,incident:vec3f,pad2:u32,
}
@group(0) @binding(12) var<storage,read_write> evidence:AlbedoEvidence;

fn hit_uv(tri:u32,b:vec2f)->vec2f {
    let i=tri*3u;
    return corners[i].uv*(1.-b.x-b.y)+corners[i+1u].uv*b.x+corners[i+2u].uv*b.y;
}

fn shading_normal(s:Surface,tri:u32,b:vec2f,face:vec3f)->vec3f {
    if s.kind!=4u {return face;}
    let i=tri*3u;
    let a0=corners[i]; let a1=corners[i+1u]; let a2=corners[i+2u];
    let n=vec3f(a0.nxy,a0.nz)*(1.-b.x-b.y)+vec3f(a1.nxy,a1.nz)*b.x+vec3f(a2.nxy,a2.nz)*b.y;
    if dot(n,n)<1e-12 || dot(n,face)<=0. {return vec3f(0.);}
    return normalize(n);
}

fn rigid_albedo(s:Surface,tri:u32,bary:vec2f)->vec4f {
    if s.kind==0u {return vec4f(s.albedo,1.);}
    if s.kind!=4u {return vec4f(0.);}
    atomicAdd(&evidence.sampled,1u);
    // The raster's actual mip-tail view maps level zero to its first resident mip.
    // Its sRGB view decodes before filtering. Opaque materials ignore texel alpha.
    let texel=textureSampleLevel(raster_albedo,raster_sampler,hit_uv(tri,bary),0.);
    return vec4f(s.albedo*texel.rgb,1.);
}

fn record_rigid_sample(s:Surface,tri:u32,bary:vec2f,albedo:vec3f,ndl:f32,incident:vec3f) {
    if s.kind!=4u {return;}
    if atomicAdd(&evidence.lit,1u)==0u {
        evidence.tri=tri;
        evidence.bary=bary;
        evidence.uv=hit_uv(tri,bary);
        evidence.albedo=albedo;
        evidence.cosine=ndl;
        evidence.incident=incident;
    }
}
