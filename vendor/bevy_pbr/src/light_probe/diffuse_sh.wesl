import package::render::utils::sample_cube_dir;

@group(0) @binding(0) var source: texture_2d_array<f32>;
@group(0) @binding(1) var<storage, read_write> moments: array<vec4f>;
@group(0) @binding(2) var diffuse: texture_storage_2d_array<rgba16float, write>;

const COEFFICIENTS: u32 = 9u;
const LANES: u32 = 64u;
var<workgroup> partial: array<array<vec4f, 9>, 64>;

fn basis(d: vec3f) -> array<f32, 9> {
    return array<f32, 9>(
        0.282094792, 0.488602512*d.x, 0.488602512*d.y, 0.488602512*d.z,
        1.092548431*d.x*d.y, 1.092548431*d.y*d.z, 1.092548431*d.x*d.z,
        0.315391565*(3.0*d.z*d.z - 1.0), 0.546274215*(d.x*d.x - d.y*d.y)
    );
}

// Project all mip-zero texel centres. The cubemap Jacobian is proportional to
// (1 + u*u + v*v)^(-3/2); the reduction normalizes the sum over all six faces.
@compute @workgroup_size(64)
fn project(@builtin(workgroup_id) group: vec3u, @builtin(local_invocation_index) lane: u32,
           @builtin(num_workgroups) groups: vec3u) {
    let size = textureDimensions(source, 0);
    var sum: array<vec4f, 9>;
    for (var i = group.x*LANES + lane; i < size.x*size.y; i += groups.x*LANES) {
        let pixel = vec2u(i % size.x, i / size.x);
        let uv = (vec2f(pixel) + 0.5) / vec2f(size);
        let face_uv = 2.0 * uv - 1.0;
        let inverse_length = inverseSqrt(1.0 + dot(face_uv, face_uv));
        let weight = inverse_length * inverse_length * inverse_length;
        let direction = sample_cube_dir(uv, group.z);
        let y = basis(direction);
        let rgb = textureLoad(source, pixel, group.z, 0).rgb * weight;
        for (var k = 0u; k < COEFFICIENTS; k++) {
            sum[k] += vec4f(rgb * y[k], weight);
        }
    }
    partial[lane] = sum;
    workgroupBarrier();
    for (var stride = LANES/2u; stride > 0u; stride /= 2u) {
        if lane < stride {
            for (var k = 0u; k < COEFFICIENTS; k++) {
                partial[lane][k] += partial[lane+stride][k];
            }
        }
        workgroupBarrier();
    }
    if lane < COEFFICIENTS {
        moments[(group.z*groups.x + group.x)*COEFFICIENTS + lane] = partial[0][lane];
    }
}

@compute @workgroup_size(64)
fn reduce(@builtin(workgroup_id) group: vec3u, @builtin(local_invocation_index) lane: u32) {
    let first_final = arrayLength(&moments) - COEFFICIENTS;
    var sum = vec4f(0.0);
    for (var i = lane*COEFFICIENTS + group.x; i < first_final; i += LANES*COEFFICIENTS) {
        sum += moments[i];
    }
    partial[lane][0] = sum;
    workgroupBarrier();
    for (var stride = LANES/2u; stride > 0u; stride /= 2u) {
        if lane < stride { partial[lane][0] += partial[lane+stride][0]; }
        workgroupBarrier();
    }
    if lane == 0u {
        let integral = partial[0][0];
        // Normalized incident radiance followed by cosine convolution divided by π.
        let band_scale = select(select(0.25, 2.0/3.0, group.x < 4u), 1.0, group.x == 0u);
        moments[first_final + group.x] = vec4f(integral.rgb * (12.5663706144/integral.w) * band_scale, 0.0);
    }
}

@compute @workgroup_size(8, 8)
fn reconstruct(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(diffuse);
    if any(id.xy >= size) { return; }
    let uv = (vec2f(id.xy) + 0.5) / vec2f(size);
    let y = basis(sample_cube_dir(uv, id.z));
    let first_final = arrayLength(&moments) - COEFFICIENTS;
    var rgb = vec3f(0.0);
    for (var k = 0u; k < COEFFICIENTS; k++) { rgb += moments[first_final+k].rgb * y[k]; }
    textureStore(diffuse, id.xy, id.z, vec4f(max(rgb, vec3f(0.0)), 1.0));
}
