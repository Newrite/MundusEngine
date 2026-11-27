import package::render::mesh_types::Mesh;
import bevy_render::view::View;

struct CullJob {
    center: vec3<f32>,
    first_row: u32,
    half_extents: vec3<f32>,
    row_count: u32,
    index_count: u32,
    first_index: u32,
    base_vertex: i32,
    test_frustum: u32,
    bindings: vec2<u32>,
    _pad: vec2<u32>,
    group_center: vec3<f32>,
    test_group: u32,
    group_half_extents: vec3<f32>,
    _group_pad: u32,
}

struct VisibleRow {
    model_row: u32,
    material_slot: u32,
    metadata_index: u32,
}

struct DrawIndexed {
    index_count: u32,
    instance_count: u32,
    first_index: u32,
    base_vertex: i32,
    first_instance: u32,
}

struct Dispatch {
    first_active_job: u32,
}

struct DrawCounts {
    draws: atomic<u32>,
    observed_draws: atomic<u32>,
    observed_rows: atomic<u32>,
    observed_indices_low: atomic<u32>,
    observed_indices_high: atomic<u32>,
    active_jobs: array<u32>,
}

@group(0) @binding(0) var<storage> models: array<Mesh>;
@group(0) @binding(1) var<storage> jobs: array<CullJob>;
@group(0) @binding(2) var<storage, read_write> args: array<DrawIndexed>;
@group(0) @binding(3) var<storage, read_write> visible_rows: array<VisibleRow>;
@group(0) @binding(4) var<storage, read_write> counts: DrawCounts;
@group(0) @binding(5) var<uniform> view: View;
var<immediate> dispatch: Dispatch;

var<workgroup> visible_count: atomic<u32>;
var<workgroup> eligible: u32;

fn intersects_group(job: CullJob) -> bool {
    let world_to_clip = transpose(view.clip_from_world);
    let w = world_to_clip[3];
    let frustum = array(w + world_to_clip[0], w - world_to_clip[0],
        w + world_to_clip[1], w - world_to_clip[1], w - world_to_clip[2]);
    for (var i = 0u; i < 5u; i++) {
        let plane = frustum[i];
        let radius = dot(abs(plane.xyz), job.group_half_extents);
        let distance = dot(plane.xyz, job.group_center) + plane.w;
        let margin = 0.001 + 0.000004 * (abs(plane.w) + radius + dot(abs(plane.xyz), abs(job.group_center)));
        if distance + radius < -margin {
            return false;
        }
    }
    return true;
}

fn intersects_frustum(job: CullJob, model: mat3x4<f32>) -> bool {
    let world_to_clip = transpose(view.clip_from_world);
    let w = world_to_clip[3];
    // Use the jittered projection used by raster. Keep the four sides and
    // reverse-Z near plane. The hardware handles the far plane on finite views.
    let frustum = array(w + world_to_clip[0], w - world_to_clip[0],
        w + world_to_clip[1], w - world_to_clip[1], w - world_to_clip[2]);
    // The model rows are stored transposed. Project each plane into model
    // space to bound the complete oriented box, including nonuniform scale.
    for (var i = 0u; i < 5u; i++) {
        let plane = frustum[i];
        let local_plane = plane.x * model[0].xyz + plane.y * model[1].xyz + plane.z * model[2].xyz;
        let origin_distance = dot(plane.xyz, vec3(model[0].w, model[1].w, model[2].w)) + plane.w;
        let radius = dot(abs(local_plane), job.half_extents);
        let distance = dot(local_plane, job.center) + origin_distance;
        // Keep rounding and edge pixels conservative at large world coordinates.
        let world_scale = dot(abs(plane.xyz), abs(vec3(model[0].w, model[1].w, model[2].w)));
        let margin = 0.001 + 0.000004 * (abs(plane.w) + world_scale + radius + dot(abs(local_plane), abs(job.center)));
        if distance + radius < -margin {
            return false;
        }
    }
    return true;
}

@if(STATIC_SCENE_STATISTICS)
fn observe_draw(index_count: u32, count: u32) {
    atomicAdd(&counts.observed_draws, 1u);
    atomicAdd(&counts.observed_rows, count);
    // Accumulate a 64-bit product with 32-bit storage atomics.
    let mask = 0xffffu;
    let low_product = (index_count & mask) * (count & mask);
    let cross_a = (index_count >> 16u) * (count & mask) + (low_product >> 16u);
    let cross_b = (index_count & mask) * (count >> 16u) + (cross_a & mask);
    let low = (cross_b << 16u) | (low_product & mask);
    let high = (index_count >> 16u) * (count >> 16u) + (cross_a >> 16u) + (cross_b >> 16u);
    let previous = atomicAdd(&counts.observed_indices_low, low);
    atomicAdd(&counts.observed_indices_high, high + select(0u, 1u, previous > 0xffffffffu - low));
}

@compute @workgroup_size(64)
fn cull(@builtin(workgroup_id) workgroup: vec3<u32>, @builtin(local_invocation_index) lane: u32) {
    let job_index = counts.active_jobs[dispatch.first_active_job + workgroup.x];
    let job = jobs[job_index];
    if lane == 0u {
        eligible = select(0u, 1u, job.test_group == 0u || intersects_group(job));
    }
    if workgroupUniformLoad(&eligible) == 0u {
        return;
    }
    for (var offset = lane; offset < job.row_count; offset += 64u) {
        let row = job.first_row + offset;
        if job.test_frustum == 0u || intersects_frustum(job, models[row].world_from_local) {
            let compact = atomicAdd(&visible_count, 1u);
            visible_rows[job.first_row + compact] = VisibleRow(row, job.bindings.x, job.bindings.y);
        }
    }
    workgroupBarrier();
    if lane == 0u {
        let count = atomicLoad(&visible_count);
        if count != 0u {
            let arg = atomicAdd(&counts.draws, 1u);
            args[arg] = DrawIndexed(job.index_count, count, job.first_index, job.base_vertex, job.first_row);
            @if(STATIC_SCENE_STATISTICS)
            observe_draw(job.index_count, count);
        }
    }
}
