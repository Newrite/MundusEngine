enable wgpu_ray_query;

struct Ray {origin: vec4f, direction: vec4f}
struct Sample {ids: vec4u, uv_alpha: vec4f, distances: vec4f}
struct Material {cutoff: f32, is_current: u32, padding: u32, base_alpha: f32}
@group(0) @binding(0) var scene: acceleration_structure;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var tex_sampler: sampler;
@group(0) @binding(3) var<storage,read> indices: array<u32>;
@group(0) @binding(4) var<storage,read> uvs: array<vec2f>;
@group(0) @binding(5) var<storage,read> rays: array<Ray>;
@group(0) @binding(6) var<storage,read_write> output: array<Sample>;
@group(0) @binding(7) var<uniform> material: Material;

@compute @workgroup_size(32)
fn trace(@builtin(global_invocation_id) id:vec3u) {
    if id.x >= arrayLength(&rays) { return; }
    var q:ray_query;
    let ray=rays[id.x];
    rayQueryInitialize(&q,scene,RayDesc(0u,255u,0.00001,0.10,ray.origin.xyz,ray.direction.xyz));
    var uv_alpha=vec4f(0.0);
    var candidate_t=0.0;
    var candidate_primitive=0xffffffffu;
    while rayQueryProceed(&q) {
        let c=rayQueryGetCandidateIntersection(&q);
        let first=3u*c.primitive_index;
        let b=c.barycentrics;
        let uv=uvs[indices[first]]*(1.0-b.x-b.y)+uvs[indices[first+1u]]*b.x+uvs[indices[first+2u]]*b.y;
        candidate_t=c.t;
        candidate_primitive=c.primitive_index;
        if material.is_current == 0u {
            // A nearer known opaque hit can supersede this unknown candidate.
            rayQueryConfirmIntersection(&q);
        } else {
            let alpha=material.base_alpha*textureSampleLevel(tex,tex_sampler,uv,0.0).a;
            let edge=textureSampleLevel(tex,tex_sampler,uv+vec2f(1.0,-1.0),0.0).a;
            uv_alpha=vec4f(uv,alpha,edge);
            if alpha>=material.cutoff { rayQueryConfirmIntersection(&q); }
        }
    }
    let hit=rayQueryGetCommittedIntersection(&q);
    let known=hit.kind!=RAY_QUERY_INTERSECTION_NONE &&
        (hit.instance_custom_data!=1u || material.is_current != 0u);
    output[id.x]=Sample(vec4u(hit.instance_custom_data,select(0u,1u,known),hit.primitive_index,candidate_primitive),
        uv_alpha,vec4f(hit.t,candidate_t,0.0,0.0));
}
