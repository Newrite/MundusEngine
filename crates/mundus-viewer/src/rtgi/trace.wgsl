enable wgpu_ray_query;

struct Params {
    origin: vec3f, samples: u32,
    extent: vec3f, ray_length: f32,
    to_sun: vec3f, pad0: u32,
    sun_irradiance: vec3f, pad1: u32,
    first: u32, end: u32, pad2: u32, pad3: u32,
    domain_min:vec4f, domain_max:vec4f, room_min:vec4f, room_max:vec4f,
    unknown_count:u32, horizon_bins:u32, pad5:u32, pad6:u32,
    spot_position_range:vec4f, spot_direction_scale:vec4f, spot_candela_offset:vec4f,
}
struct Surface {
    albedo: vec3f, kind: u32,
    first_face: u32, cutoff: f32, pad1: u32, pad2: u32,
}
struct Counters {
    hits: atomic<u32>, known: atomic<u32>, lit: atomic<u32>, occluded: atomic<u32>,
    covered_lobes: atomic<u32>, lit_lobes: atomic<u32>, max_radiance: atomic<u32>, unknown: atomic<u32>,
    terrain_hits:atomic<u32>, rigid_hits:atomic<u32>, boundary_unknown:atomic<u32>, region_unknown:atomic<u32>,
    terrain_known:atomic<u32>, rigid_known:atomic<u32>, terrain_lit:atomic<u32>, rigid_lit:atomic<u32>,
    far_terrain_lit:atomic<u32>, far_rigid_lit:atomic<u32>,
    spot_rays:atomic<u32>, spot_visible:atomic<u32>, spot_blocked:atomic<u32>, spot_unknown:atomic<u32>,
}
@group(0) @binding(0) var scene: acceleration_structure;
@group(0) @binding(1) var atlas: texture_storage_3d<rgba16float, write>;
@group(0) @binding(2) var<uniform> p: Params;
@group(0) @binding(3) var<storage, read> surfaces: array<Surface>;
@group(0) @binding(4) var<storage, read> face_normals: array<vec4f>;
@group(0) @binding(5) var<storage, read_write> counts: Counters;
@group(0) @binding(6) var<storage,read> terrain_colors:array<vec4f>;
struct Bounds {lo:vec4f,hi:vec4f}
@group(0) @binding(7) var<storage,read> unknown_regions:array<Bounds>;
@group(0) @binding(8) var<storage,read> horizon:array<f32>;

// Closed intervals handle rays parallel to a slab and starts inside a region.
fn interval(o:vec3f,d:vec3f,lo:vec3f,hi:vec3f)->vec2f {
    var span=vec2f(0.,p.ray_length);
    for(var i=0u;i<3u;i++){
        if d[i]==0. {
            if o[i]<lo[i] || o[i]>hi[i] {return vec2f(1.,-1.);}
        } else {
            let a=(lo[i]-o[i])/d[i];
            let b=(hi[i]-o[i])/d[i];
            span=vec2f(max(span.x,min(a,b)),min(span.y,max(a,b)));
        }
    }
    return span;
}

fn unknown_before(o:vec3f,d:vec3f,t:f32)->bool {
    for(var i=0u;i<p.unknown_count;i++){
        let b=unknown_regions[i];
        let span=interval(o,d,b.lo.xyz,b.hi.xyz);
        if span.x<=span.y && span.x<=t {
            atomicAdd(&counts.region_unknown,1u);
            return true;
        }
    }
    return false;
}

// The near query already tested every admitted caster up to this exit. Use
// the baked supremum only for a side of the exact certified horizontal cell.
fn remote_sun_clear(o: vec3f, t: f32) -> bool {
    if p.horizon_bins == 0u { return false; }
    let d = p.to_sun.xz;
    let lo = p.domain_min.xz;
    let hi = p.domain_max.xz;
    let edge = select(lo, hi, d > vec2f(0.));
    var distance = vec2f(p.ray_length + 1.);
    for (var i = 0u; i < 2u; i++) {
        if d[i] != 0. { distance[i] = (edge[i] - o.xz[i]) / d[i]; }
    }
    let side = select(0u, 1u, distance.y < distance.x);
    if distance[side] != t || abs(distance.x - distance.y) <= 0.001 { return false; }
    let other = 1u - side;
    let exit = o + t * p.to_sun;
    let u = (exit.xz[other] - lo[other]) / (hi[other] - lo[other]);
    if u < 0. || u > 1. { return false; }
    let bin = min(u32(u * f32(p.horizon_bins)), p.horizon_bins - 1u);
    return exit.y > horizon[side * p.horizon_bins + bin];
}

// Return incident radiance and whether it is known for this room's one-bounce
// estimator. A portal can admit unknown geometry on either segment.
fn certified(value:vec3f,terrain:bool,lit:bool)->vec4f {
    if terrain {
        atomicAdd(&counts.terrain_known,1u);
        if lit {atomicAdd(&counts.terrain_lit,1u);}
    } else {
        atomicAdd(&counts.rigid_known,1u);
        if lit {atomicAdd(&counts.rigid_lit,1u);}
    }
    return vec4f(value,1.);
}

// Unknown candidates do not occlude a closer proven surface. Traversal order is
// implementation-defined; remember the nearest ambiguous distance on the segment.
struct SceneHit { hit: RayIntersection, unknown: bool }
// Match Bevy's point/range falloff and squared spot cone. Occlusion is a
// finite surface-to-light segment in the current TLAS, independent of sunlight.
fn spot_irradiance(point: vec3f, geometric: vec3f, shading: vec3f) -> vec4f {
    let dark = vec4f(0., 0., 0., 1.);
    if p.spot_position_range.w == 0. { return dark; }
    let delta = p.spot_position_range.xyz - point;
    let distance2 = dot(delta, delta);
    if distance2 <= 1e-8 { return vec4f(0.); }
    let l = delta * inverseSqrt(distance2);
    let ndl = max(dot(shading, l), 0.);
    let range_factor = distance2 * p.spot_position_range.w;
    let falloff = clamp(1. - range_factor * range_factor, 0., 1.);
    let cone = clamp(dot(p.spot_direction_scale.xyz, -l) * p.spot_direction_scale.w + p.spot_candela_offset.w, 0., 1.);
    if dot(geometric,l) <= 0. || ndl * falloff * cone == 0. { return dark; }
    let origin = point + geometric * 0.002;
    let segment = p.spot_position_range.xyz - origin;
    let distance = length(segment);
    if distance <= 0.001 || any(origin < p.domain_min.xyz) || any(origin > p.domain_max.xyz) ||
            any(p.spot_position_range.xyz < p.domain_min.xyz) || any(p.spot_position_range.xyz > p.domain_max.xyz) {
        atomicAdd(&counts.spot_unknown, 1u); return vec4f(0.);
    }
    let direction = segment / distance;
    atomicAdd(&counts.spot_rays, 1u);
    let blocker = closest_hit(origin, direction, distance, true);
    let hit = blocker.hit;
    if blocker.unknown || unknown_before(origin, direction, select(distance, hit.t, hit.kind != RAY_QUERY_INTERSECTION_NONE)) {
        atomicAdd(&counts.spot_unknown, 1u); return vec4f(0.);
    }
    if hit.kind != RAY_QUERY_INTERSECTION_NONE {
        if surfaces[hit.instance_custom_data].kind == 2u { atomicAdd(&counts.spot_unknown,1u); return vec4f(0.); }
        atomicAdd(&counts.spot_blocked, 1u); return dark;
    }
    atomicAdd(&counts.spot_visible, 1u);
    return vec4f(p.spot_candela_offset.xyz * (ndl * falloff * falloff * cone * cone / max(distance2, 0.0001)), 1.);
}

fn sample_bounce(origin: vec3f, direction: vec3f) -> vec4f {
    let limit=interval(origin,direction,p.domain_min.xyz,p.domain_max.xyz).y;
    if limit<=0.001 {return vec4f(0.);}
    let primary = closest_hit(origin, direction, limit, false);
    let hit = primary.hit;
    if primary.unknown || hit.kind == RAY_QUERY_INTERSECTION_NONE { return vec4f(0.0); }
    atomicAdd(&counts.hits, 1u);
    let surface = surfaces[hit.instance_custom_data];
    let terrain=surface.kind==3u;
    if terrain {atomicAdd(&counts.terrain_hits,1u);}
    else {atomicAdd(&counts.rigid_hits,1u);}
    if unknown_before(origin,direction,hit.t) {return vec4f(0.);}
    var albedo=surface.albedo;
    if terrain {
        let i=hit.primitive_index*3u;
        let uv=hit.barycentrics;
        albedo=terrain_colors[i].rgb*(1.-uv.x-uv.y)+terrain_colors[i+1u].rgb*uv.x+terrain_colors[i+2u].rgb*uv.y;
    } else {
        let rigid=rigid_albedo(surface,hit.primitive_index,hit.barycentrics);
        if rigid.a==0. {return vec4f(0.);}
        albedo=rigid.rgb;
    }
    // Poses are rigid, so object_to_world transforms a geometric normal without scaling.
    let local_face=face_normals[surface.first_face + hit.primitive_index].xyz;
    let n = hit.object_to_world * vec4f(local_face,0.);
    let local_shading=shading_normal(surface,hit.primitive_index,hit.barycentrics,local_face);
    if (surface.kind==4u || surface.kind==5u) && dot(local_shading,local_shading)==0.{return vec4f(0.);}
    let shading=hit.object_to_world*vec4f(local_shading,0.);
    let ndl=select(0.,max(0.,dot(shading,p.to_sun)),dot(n,p.to_sun)>0.);
    if dot(n, -direction) <= 0.0 { return vec4f(0.0); }
    let local = spot_irradiance(origin + hit.t * direction, n, shading);
    if local.a == 0. { return vec4f(0.); }
    let bounce = albedo * (local.rgb / 3.14159265);
    if ndl == 0.0 { return certified(bounce,terrain,false); }
    let pos = origin + hit.t * direction + 0.002 * n;
    if any(pos<p.domain_min.xyz) || any(pos>p.domain_max.xyz) {return vec4f(0.);}
    let domain_exit=interval(pos,p.to_sun,p.domain_min.xyz,p.domain_max.xyz).y;
    let room_exit=interval(pos,p.to_sun,p.room_min.xyz,p.room_max.xyz).y;
    if domain_exit<=0.001{return vec4f(0.);}
    let blocker = closest_hit(pos, p.to_sun, domain_exit, true);
    if blocker.unknown {return vec4f(0.);}
    let shadow = blocker.hit;
    if unknown_before(pos,p.to_sun,select(domain_exit,shadow.t,shadow.kind!=RAY_QUERY_INTERSECTION_NONE)){return vec4f(0.);}
    if shadow.kind != RAY_QUERY_INTERSECTION_NONE {
        if surfaces[shadow.instance_custom_data].kind == 2u { return vec4f(0.0); }
        atomicAdd(&counts.occluded, 1u);
        return certified(bounce,terrain,false);
    }
    if domain_exit < room_exit {
        if !remote_sun_clear(pos, domain_exit) {
            atomicAdd(&counts.boundary_unknown,1u);
            return vec4f(0.);
        }
        if terrain { atomicAdd(&counts.far_terrain_lit,1u); }
        else { atomicAdd(&counts.far_rigid_lit,1u); }
    }
    atomicAdd(&counts.lit, 1u);
    let incident=albedo * p.sun_irradiance * (ndl / 3.14159265);
    record_rigid_sample(surface,hit.primitive_index,hit.barycentrics,albedo,ndl,incident);
    return certified(incident + bounce,terrain,true);
}

fn probe_position(id: vec3u, grid: vec3u) -> vec3f {
    return p.origin + (vec3f(id) + 0.5) / vec3f(grid) * p.extent;
}

fn fibonacci_direction(i: u32) -> vec3f {
    let y = 1.0 - 2.0 * (f32(i) + 0.5) / f32(p.samples);
    let r = sqrt(max(0.0, 1.0 - y*y));
    let angle = 2.39996323 * f32(i);
    return vec3f(cos(angle)*r, y, sin(angle)*r);
}

fn write_lobe(id: vec3u, grid: vec3u, lobe: u32, sum: vec4f, weight: f32) {
    // Normalize by all ray weights. Unknown segments yield zero premultiplied
    // RGB and alpha, retaining the consumer's environment diffuse there.
    var result = sum / max(weight, 1e-6);
    if !all(result.rgb <= vec3f(65504.0)) { result = vec4f(0.0); }
    let peak = max(result.r, max(result.g, result.b));
    if result.a > 0.0 { atomicAdd(&counts.covered_lobes, 1u); }
    if peak > 0.0 { atomicAdd(&counts.lit_lobes, 1u); atomicMax(&counts.max_radiance, bitcast<u32>(peak)); }
    textureStore(atlas, id + vec3u(0, (lobe%2u)*grid.y, (lobe/2u)*grid.z), result);
}

@compute @workgroup_size(64)
fn update(@builtin(global_invocation_id) dispatch_id: vec3u) {
    let grid = textureDimensions(atlas) / vec3u(1, 2, 3);
    let index = p.first + dispatch_id.x;
    if index >= p.end { return; }
    let id = vec3u(index % grid.x, index / grid.x % grid.y, index / (grid.x * grid.y));
    let pos = probe_position(id, grid);
    var lobes: array<vec4f, 6>;
    var weights: array<f32, 6>;
    // A deterministic spherical Fibonacci quadrature keeps a stationary room stable.
    for (var i = 0u; i < p.samples; i++) {
        let dir = fibonacci_direction(i);
        let value = sample_bounce(pos, dir);
        if value.a > 0.0 { atomicAdd(&counts.known, 1u); }
        else { atomicAdd(&counts.unknown, 1u); }
        for (var axis = 0u; axis < 3u; axis++) {
            let lobe = 2u*axis + select(0u, 1u, dir[axis] < 0.0);
            let weight = abs(dir[axis]);
            lobes[lobe] += value * weight;
            weights[lobe] += weight;
        }
    }
    for (var lobe = 0u; lobe < 6u; lobe++) {
        write_lobe(id, grid, lobe, lobes[lobe], weights[lobe]);
    }
}

// A workgroup owns exactly one probe. Each of six reduction lanes reads the
// Fibonacci samples in their original order across all 64-ray blocks.
var<workgroup> directions: array<vec3f, 64>;
var<workgroup> values: array<vec4f, 64>;

@compute @workgroup_size(64)
fn update_ray_group(@builtin(workgroup_id) group: vec3u, @builtin(local_invocation_index) lane: u32) {
    let grid = textureDimensions(atlas) / vec3u(1, 2, 3);
    let index = p.first + group.x;
    if index >= p.end { return; }
    let id = vec3u(index % grid.x, index / grid.x % grid.y, index / (grid.x * grid.y));
    let pos = probe_position(id, grid);
    var sum = vec4f(0.);
    var weight = 0.;
    for (var first = 0u; first < p.samples; first += 64u) {
        let count = min(64u, p.samples - first);
        if lane < count {
            let dir = fibonacci_direction(first + lane);
            let value = sample_bounce(pos, dir);
            if value.a > 0. { atomicAdd(&counts.known, 1u); }
            else { atomicAdd(&counts.unknown, 1u); }
            directions[lane] = dir;
            values[lane] = value;
        }
        workgroupBarrier();
        if lane < 6u {
            for (var i = 0u; i < count; i++) {
                let d = directions[i][lane / 2u];
                if (lane % 2u) == u32(d < 0.) {
                    sum += values[i] * abs(d);
                    weight += abs(d);
                }
            }
        }
        workgroupBarrier();
    }
    if lane < 6u { write_lobe(id, grid, lane, sum, weight); }
}
