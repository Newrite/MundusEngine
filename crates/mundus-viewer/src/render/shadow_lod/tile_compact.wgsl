struct Bounds {
    lower: vec4<f32>,
    upper: vec4<f32>,
}

struct Span {
    first_pose: u32,
    pose_count: u32,
    draw: u32,
    output_base: u32,
}

struct Projection {
    x: vec4<f32>,
    y: vec4<f32>,
}

@group(0) @binding(0) var<storage, read> bounds: array<Bounds>;
@group(0) @binding(1) var<storage, read> spans: array<Span>;
@group(0) @binding(2) var<storage, read_write> draw_counts: array<atomic<u32>>;
@group(0) @binding(3) var<storage, read_write> retained_poses: array<u32>;
@group(0) @binding(4) var<uniform> project: Projection;

fn disjoint(axis: vec4<f32>, b: Bounds) -> bool {
    let a = axis.xyz * b.lower.xyz;
    let c = axis.xyz * b.upper.xyz;
    let lo = min(a, c);
    let hi = max(a, c);
    let size = max(abs(a), abs(c));
    let magnitude = size.x + size.y + size.z + abs(axis.w);
    // Reserve outward error for the interval evaluation and the stock
    // vertex's f32 dot evaluation against these same clip coefficients.
    let guard = max(1.0e-6, magnitude * 1.9073486328125e-6);
    let min_value = lo.x + lo.y + lo.z + axis.w - guard;
    let max_value = hi.x + hi.y + hi.z + axis.w + guard;
    return min_value > 1.0 || max_value < -1.0;
}

@compute @workgroup_size(64)
fn compact(@builtin(workgroup_id) group: vec3<u32>, @builtin(local_invocation_index) thread: u32) {
    let span = spans[group.x];
    for (var i = thread; i < span.pose_count; i += 64u) {
        let pose = span.first_pose + i;
        let bound = bounds[pose];
        if disjoint(project.x, bound) || disjoint(project.y, bound) {
            continue;
        }
        let slot = atomicAdd(&draw_counts[span.draw], 1u);
        retained_poses[span.output_base + slot] = pose;
    }
}
