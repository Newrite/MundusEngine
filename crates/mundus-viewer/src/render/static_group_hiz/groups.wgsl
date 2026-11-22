struct View { clip: mat4x4<f32>, size: vec2<u32>, count: u32, pad: u32 }
struct Group { low: vec4<f32>, high: vec4<f32>, index_count:u32, first_index:u32, instances:u32, first_instance:u32 }
struct Args { index_count:u32, instances:u32, first_index:u32, base_vertex:i32, first_instance:u32 }
@group(0) @binding(0) var<uniform> view: View;
@group(0) @binding(1) var<storage,read> groups: array<Group>;
@group(0) @binding(2) var<storage,read> tiles: array<f32>;
@group(0) @binding(3) var<storage,read_write> draws: array<Args>;

struct Region { first:vec2<u32>, last:vec2<u32>, near:f32, valid:u32 }
struct Projected {region:Region, args:Args, pad:u32}
struct Resident { low:vec3<f32>,first_instance:u32, high:vec3<f32>,instances:u32 }
@group(0) @binding(4) var<storage,read_write> projected: array<Projected>;
@group(0) @binding(5) var<storage,read> resident: array<Resident>;
@group(0) @binding(6) var<storage,read> selected: array<vec2<u32>>;
@group(0) @binding(7) var<storage,read> bin_geometry: array<vec2<u32>>;

fn project_bounds(g:Group)->Region {
    var lo=vec2<f32>(1e30);var hi=vec2<f32>(-1e30);var near=0.0;
    let m=view.clip;
    let abs_m=mat4x4<f32>(abs(m[0]),abs(m[1]),abs(m[2]),abs(m[3]));
    for (var i=0u;i<8u;i++){
        let p=vec4<f32>(select(g.low.xyz,g.high.xyz,(vec3<u32>(i)&vec3<u32>(1,2,4))!=vec3<u32>(0)),1.0);
        let clip=m*p;
        let err=(abs_m*abs(p)+vec4<f32>(1.0))*0.000003814697265625;
        let l=clip-err; let h=clip+err;
        if !all(abs(l)<vec4<f32>(1e30)) || !all(abs(h)<vec4<f32>(1e30)) || l.w<=0.0 || l.z<=0.0 || h.z>=l.w {return Region();}
        lo=min(lo,min(l.xy/l.w,l.xy/h.w));hi=max(hi,max(h.xy/l.w,h.xy/h.w));near=max(near,h.z/l.w);
    }
    let size=vec2<f32>(view.size);
    let a=(vec2<f32>(lo.x,-hi.y)+1.0)*0.5*size-2.0;
    let b=(vec2<f32>(hi.x,-lo.y)+1.0)*0.5*size+2.0;
    if any(b<vec2<f32>(0)) || any(a>=size){return Region();}
    let first=vec2<u32>(clamp(a,vec2<f32>(0),size-1.0))/8u;
    let last=vec2<u32>(clamp(b,vec2<f32>(0),size-1.0))/8u;
    return Region(first,last,near+0.0000004,1u);
}

fn hidden(r:Region)->bool {
    if r.valid==0u{return false;}
    let first=r.first;let last=r.last;let z=r.near;
    let width=(view.size.x+7u)/8u;
    let center=(first+last)/2u;
    if !(tiles[center.y*width+center.x]>z){return false;}
    for(var y=first.y;y<=last.y;y++){
        for(var x=first.x;x<=last.x;x++){
            if !(tiles[y*width+x]>z){return false;}
        }
    }
    return true;
}

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id:vec3<u32>){
    if id.x>=view.count{return;}
    let g=groups[id.x];
    draws[id.x]=Args(g.index_count,select(g.instances,0u,hidden(project_bounds(g))),g.first_index,0,g.first_instance);
}

@compute @workgroup_size(64)
fn project(@builtin(global_invocation_id) id:vec3<u32>){
    if id.x>=view.count{return;}
    let s=selected[id.x];let r=resident[s.x];let geometry=bin_geometry[s.y];
    let g=Group(vec4<f32>(r.low,0.),vec4<f32>(r.high,0.),geometry.x,geometry.y,r.instances,r.first_instance);
    projected[id.x]=Projected(project_bounds(g),Args(g.index_count,g.instances,g.first_index,0,g.first_instance),0);
}

// Each depth attachment independently authorizes its physical pass. A failed
// terrain seed or an early pipeline miss never changes the full-depth decision.
@compute @workgroup_size(64)
fn classify(@builtin(global_invocation_id) id:vec3<u32>){
    if id.x>=view.count{return;}
    let g=projected[id.x];
    var a=g.args;
    if hidden(g.region){a.instances=0u;}
    draws[id.x]=a;
}
