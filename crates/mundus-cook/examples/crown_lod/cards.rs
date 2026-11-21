use super::Result;
use glam::{DVec2, DVec3};
use mundus_world::{MeshGeometry, MeshVertex};

/// Export order follows build_coastal_highlands_assets.py::spray: four fan faces,
/// each immediately followed by its separately shaded back face.
pub fn flatten(g: &MeshGeometry) -> Result<(MeshGeometry, f32, f64)> {
    let mut output = MeshGeometry {
        vertices: Vec::new(),
        indices: Vec::new(),
        skin: None,
    };
    let mut maximum = 0.0_f64;
    let mut max_normal_angle = 0.0_f64;
    if g.skin.is_some() || g.indices.is_empty() || !g.indices.len().is_multiple_of(24) {
        return Err("expected double-wound four-face foliage fans".into());
    }
    for card in g.indices.chunks_exact(24) {
        let mut fan = Vec::with_capacity(4);
        for pair in card.chunks_exact(6) {
            let v = pair
                .iter()
                .map(|&i| g.vertices.get(i as usize).copied())
                .collect::<Option<Vec<_>>>()
                .ok_or("card has an invalid vertex index")?;
            for (a, b) in v[..3].iter().zip(v[3..].iter().rev()) {
                if a.position != b.position || a.uv != b.uv {
                    return Err("card back winding differs".into());
                }
            }
            fan.push([v[0], v[1], v[2]]);
        }
        let center = fan[0][2];
        for i in 0..4 {
            let next = fan[(i + 1) % 4][0];
            if fan[i][1].position != next.position
                || fan[i][1].uv != next.uv
                || fan[i][2].position != center.position
                || fan[i][2].uv != center.uv
            {
                return Err("discontinuous source card fan".into());
            }
        }
        let corners: [MeshVertex; 4] = std::array::from_fn(|i| fan[i][0]);
        let uv = corners.map(|v| DVec2::from(v.uv.map(f64::from)));
        let pos = corners.map(|v| DVec3::from(v.position.map(f64::from)));
        if uv[0].x != uv[3].x
            || uv[1].x != uv[2].x
            || uv[0].y != uv[1].y
            || uv[2].y != uv[3].y
            || uv[1].x <= uv[0].x
            || uv[0].y <= uv[3].y
        {
            return Err("expected one rectangular atlas island".into());
        }
        let uv_center = DVec2::from(center.uv.map(f64::from));
        let f = (uv_center - uv[0]) / (uv[2] - uv[0]);
        if !f.cmpgt(DVec2::ZERO).all() || !f.cmplt(DVec2::ONE).all() {
            return Err("fan center outside card".into());
        }
        // At equal UV, both surfaces differ from the same affine map. Their
        // residuals interpolate linearly on their respective triangulations, so
        // the maximum norm is bounded by the largest vertex residual on each.
        let plane = |f: DVec2| pos[0] + (pos[1] - pos[0]) * f.x + (pos[3] - pos[0]) * f.y;
        let corner_error = pos[2].distance(plane(DVec2::ONE));
        let fold = DVec3::from(center.position.map(f64::from)).distance(plane(f));
        maximum = maximum.max(fold.max(corner_error) + corner_error);
        let normal = (pos[1] - pos[0])
            .cross(pos[3] - pos[0])
            .try_normalize()
            .ok_or("degenerate card")?;
        for face in &fan {
            for vertex in face {
                let old_normal = DVec3::from(vertex.normal.map(f64::from)).normalize();
                max_normal_angle =
                    max_normal_angle.max(normal.angle_between(old_normal).to_degrees());
            }
        }
        for sign in [1.0, -1.0] {
            let base = u32::try_from(output.vertices.len())?;
            for mut v in corners {
                v.normal = (normal * sign).as_vec3().to_array();
                output.vertices.push(v);
            }
            let order = if sign > 0.0 {
                [0, 1, 2, 0, 2, 3]
            } else {
                [2, 1, 0, 3, 2, 0]
            };
            output.indices.extend(order.map(|i| base + i));
        }
    }
    Ok((output, (maximum as f32).next_up(), max_normal_angle))
}
