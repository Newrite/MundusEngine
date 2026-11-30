// Biplanar weights and tangent frames shared by the clipmap and its near overlay.

const BIPLANAR_SHARPNESS: f32 = 4.0;

fn projection_weights(n: vec3<f32>) -> vec3<f32> {
    let w = pow(clamp((abs(n) - 0.5) * 2.0, vec3(0.0), vec3(1.0)), vec3(BIPLANAR_SHARPNESS));
    return w / (w.x + w.y + w.z);
}

// Columns: the world directions of a projection's u and v, then its axis. The
// side projections run v down the world, so textures stand upright on cliffs.
fn projection_basis(k: u32) -> mat3x3<f32> {
    if k == 0u {
        return mat3x3<f32>(vec3(0.0, 0.0, 1.0), vec3(0.0, -1.0, 0.0), vec3(1.0, 0.0, 0.0));
    }
    if k == 1u {
        return mat3x3<f32>(vec3(1.0, 0.0, 0.0), vec3(0.0, 0.0, 1.0), vec3(0.0, 1.0, 0.0));
    }
    return mat3x3<f32>(vec3(1.0, 0.0, 0.0), vec3(0.0, -1.0, 0.0), vec3(0.0, 0.0, 1.0));
}

// Whiteout blend of a tangent-space normal (x along the projection's u, y along
// its v) onto the surface normal `n`. Correct on either side of the axis, so the
// side projections need no mirroring.
fn whiteout(tn: vec3<f32>, n: vec3<f32>, b: mat3x3<f32>) -> vec3<f32> {
    return b[0] * (tn.x + dot(n, b[0]))
        + b[1] * (tn.y + dot(n, b[1]))
        + b[2] * (abs(tn.z) * dot(n, b[2]));
}
