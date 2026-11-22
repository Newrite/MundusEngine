struct Corner { uv:vec2f, nxy:vec2f, nz:f32, pad:f32 }
@group(0) @binding(9) var<storage,read> corners:array<Corner>;
@group(0) @binding(10) var raster_albedo:texture_2d<f32>;
@group(0) @binding(11) var raster_sampler:sampler;
struct AlbedoEvidence {
    sampled:atomic<u32>,lit:atomic<u32>,tri:u32,pad:u32,
    bary:vec2f,uv:vec2f,albedo:vec3f,cosine:f32,incident:vec3f,pad2:u32,
    holes:atomic<u32>, blockers:atomic<u32>, mip_unknown:atomic<u32>, side_unknown:atomic<u32>,
}
@group(0) @binding(12) var<storage,read_write> evidence:AlbedoEvidence;

fn hit_uv(tri:u32,b:vec2f)->vec2f {
    let i=tri*3u;
    return corners[i].uv*(1.-b.x-b.y)+corners[i+1u].uv*b.x+corners[i+2u].uv*b.y;
}

// 0 = hole, 1 = covered, 2 = unknown. Min/mag filtering is identical
// and isotropic for this sampler. Trilinear blending of any two agreeing
// mip levels cannot cross the cutoff. The binding witness requires a full
// chain starting at source mip zero and the actual raster sampler.
fn candidate_coverage(s: Surface, tri: u32, bary: vec2f) -> u32 {
    if s.kind != 5u { return 2u; }
    let uv = hit_uv(tri, bary);
    let levels = textureNumLevels(raster_albedo);
    let first = textureSampleLevel(raster_albedo, raster_sampler, uv, 0.).a >= s.cutoff;
    for (var level = 1u; level < levels; level++) {
        let covered = textureSampleLevel(raster_albedo, raster_sampler, uv, f32(level)).a >= s.cutoff;
        if covered != first { return 2u; }
    }
    return select(0u, 1u, first);
}

fn shading_normal(s:Surface,tri:u32,b:vec2f,face:vec3f)->vec3f {
    if s.kind!=4u && s.kind!=5u {return face;}
    let i=tri*3u;
    let a0=corners[i]; let a1=corners[i+1u]; let a2=corners[i+2u];
    let n=vec3f(a0.nxy,a0.nz)*(1.-b.x-b.y)+vec3f(a1.nxy,a1.nz)*b.x+vec3f(a2.nxy,a2.nz)*b.y;
    if dot(n,n)<1e-12 || dot(n,face)<=0. {return vec3f(0.);}
    return normalize(n);
}

fn rigid_albedo(s:Surface,tri:u32,bary:vec2f)->vec4f {
    if s.kind==0u {return vec4f(s.albedo,1.);}
    if s.kind!=4u && s.kind!=5u {return vec4f(0.);}
    atomicAdd(&evidence.sampled,1u);
    // The raster's actual mip-tail view maps level zero to its first resident mip.
    // Its sRGB view decodes before filtering. Opaque materials ignore texel alpha.
    let texel=textureSampleLevel(raster_albedo,raster_sampler,hit_uv(tri,bary),0.);
    return vec4f(s.albedo*texel.rgb,1.);
}

fn record_rigid_sample(s:Surface,tri:u32,bary:vec2f,albedo:vec3f,ndl:f32,incident:vec3f) {
    if s.kind!=4u && s.kind!=5u {return;}
    if atomicAdd(&evidence.lit,1u)==0u {
        evidence.tri=tri;
        evidence.bary=bary;
        evidence.uv=hit_uv(tri,bary);
        evidence.albedo=albedo;
        evidence.cosine=ndl;
        evidence.incident=incident;
    }
}

fn closest_hit(origin: vec3f, direction: vec3f, limit: f32, from_light: bool) -> SceneHit {
    var q: ray_query;
    rayQueryInitialize(&q, scene, RayDesc(0u, 0xffu, 0.001, limit, origin, direction));
    var uncertain = 3.4028234e38;
    while rayQueryProceed(&q) {
        let hit = rayQueryGetCandidateIntersection(&q);
        let surface = surfaces[hit.instance_custom_data];
        let coverage = candidate_coverage(surface, hit.primitive_index, hit.barycentrics);
        if coverage == 0u {
            atomicAdd(&evidence.holes, 1u);
            continue;
        }
        let face = hit.object_to_world * vec4f(face_normals[surface.first_face + hit.primitive_index].xyz, 0.);
        // Raster winding faces the viewer on the primary segment and the sun on the return.
        if coverage == 1u && dot(face, select(-direction, direction, from_light)) > 0. {
            atomicAdd(&evidence.blockers, 1u);
            rayQueryConfirmIntersection(&q);
        } else {
            if coverage == 2u { atomicAdd(&evidence.mip_unknown, 1u); }
            else { atomicAdd(&evidence.side_unknown, 1u); }
            uncertain = min(uncertain, hit.t);
        }
    }
    let hit = rayQueryGetCommittedIntersection(&q);
    let distance = select(limit, hit.t, hit.kind != RAY_QUERY_INTERSECTION_NONE);
    return SceneHit(hit, uncertain <= distance);
}
