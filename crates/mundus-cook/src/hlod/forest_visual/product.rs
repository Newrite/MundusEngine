use mundus_world::hlod::forest_visual::geometry::VisualForestMesh;
use mundus_world::{Bounds, MeshAsset, MeshLod, WorldError};

use super::{invalid, io, require_grant};

const MAGIC: &[u8; 8] = b"MNDVF01\0";
const HEADER_BYTES: usize = MAGIC.len() + 32 + 32 + 48 + 8;

pub fn encode_product(
    fingerprint: [u8; 32],
    mesh: &VisualForestMesh,
    max_bytes: u64,
) -> Result<Vec<u8>, WorldError> {
    if mesh.geometry.skin.is_some() || !mesh.geometry.tangents.is_empty() {
        return Err(invalid(
            "visual forest geometry must be rigid and untextured",
        ));
    }
    let vertices = u32::try_from(mesh.geometry.vertices.len())
        .map_err(|_| invalid("visual forest vertex count exceeds u32"))?;
    let indices = u32::try_from(mesh.geometry.indices.len())
        .map_err(|_| invalid("visual forest index count exceeds u32"))?;
    let asset = descriptor(mesh.bounds, vertices, indices)?;
    let len = asset.byte_len().expect("validated mesh size") + HEADER_BYTES as u64;
    require_grant("visual forest product", len, max_bytes)?;
    validate_placement(mesh.origin, mesh.bounds, mesh.color)?;
    mesh.geometry.validate(&mesh.bounds)?;

    let mut output = Vec::new();
    let capacity =
        usize::try_from(len).map_err(|_| invalid("visual forest body exceeds address space"))?;
    output
        .try_reserve_exact(capacity)
        .map_err(|error| invalid(format!("cannot allocate visual forest product: {error}")))?;
    output.extend_from_slice(MAGIC);
    output.extend_from_slice(&fingerprint);
    let checksum_start = output.len();
    output.extend_from_slice(&[0; 32]);
    let body_start = output.len();
    for value in mesh
        .origin
        .into_iter()
        .chain(mesh.bounds.min)
        .chain(mesh.bounds.max)
        .chain(mesh.color)
    {
        output.extend_from_slice(&value.to_le_bytes());
    }
    output.extend_from_slice(&vertices.to_le_bytes());
    output.extend_from_slice(&indices.to_le_bytes());
    crate::mesh::write_geometry(&mut output, &mesh.geometry)
        .map_err(|error| io("visual forest product", error))?;
    let checksum = blake3::hash(&output[body_start..]);
    output[checksum_start..body_start].copy_from_slice(checksum.as_bytes());
    Ok(output)
}

pub fn decode_product(fingerprint: [u8; 32], bytes: &[u8]) -> Result<VisualForestMesh, WorldError> {
    let Some((header, geometry)) = bytes.split_at_checked(HEADER_BYTES) else {
        return Err(invalid("truncated visual forest product"));
    };
    let (magic, rest) = header.split_at(MAGIC.len());
    let (input, rest) = rest.split_at(32);
    let (checksum, metadata) = rest.split_at(32);
    if magic != MAGIC || input != fingerprint {
        return Err(invalid(
            "visual forest product format or input identity differs",
        ));
    }
    if checksum != blake3::hash(&bytes[HEADER_BYTES - metadata.len()..]).as_bytes() {
        return Err(invalid("visual forest product body digest differs"));
    }
    let (fields, _) = metadata.as_chunks::<4>();
    let mut fields = fields.iter().copied();
    let mut vector =
        || std::array::from_fn(|_| f32::from_le_bytes(fields.next().expect("fixed metadata")));
    let origin = vector();
    let bounds = Bounds {
        min: vector(),
        max: vector(),
    };
    let color = vector();
    let vertices = u32::from_le_bytes(fields.next().expect("fixed metadata"));
    let indices = u32::from_le_bytes(fields.next().expect("fixed metadata"));
    validate_placement(origin, bounds, color)?;
    let geometry = descriptor(bounds, vertices, indices)?.decode_lod(0, geometry)?;
    Ok(VisualForestMesh {
        origin,
        geometry,
        bounds,
        color,
    })
}

fn validate_placement(origin: [f32; 3], bounds: Bounds, color: [f32; 3]) -> Result<(), WorldError> {
    if origin
        .into_iter()
        .zip(bounds.min)
        .zip(bounds.max)
        .any(|((origin, min), max)| !(origin + min).is_finite() || !(origin + max).is_finite())
        || color
            .into_iter()
            .any(|channel| !(0.0..=1.0).contains(&channel))
    {
        return Err(invalid("invalid visual forest mesh placement or color"));
    }
    Ok(())
}

fn descriptor(bounds: Bounds, vertices: u32, indices: u32) -> Result<MeshAsset, WorldError> {
    let asset = MeshAsset {
        id: "forest-visual".into(),
        key: "forest-visual.mesh".into(),
        bounds,
        lods: vec![MeshLod {
            vertices,
            indices,
            error: 0.0,
        }],
        tangents: false,
        skin: None,
    };
    asset.validate()?;
    Ok(asset)
}

#[cfg(test)]
mod tests {
    use mundus_world::{MeshGeometry, MeshVertex};

    use super::*;

    #[test]
    fn product_round_trips_and_rejects_foreign_or_damaged_bytes() {
        let mesh = VisualForestMesh {
            origin: [256.0, 30.0, -512.0],
            geometry: MeshGeometry {
                vertices: [[0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]]
                    .map(|position| MeshVertex {
                        position,
                        normal: [0.0, 1.0, 0.0],
                        uv: [0.0; 2],
                    })
                    .to_vec(),
                tangents: Vec::new(),
                indices: vec![0, 1, 2],
                skin: None,
            },
            bounds: Bounds {
                min: [0.0; 3],
                max: [1.0, 0.0, 1.0],
            },
            color: [0.05, 0.1, 0.03],
        };
        let mut body = encode_product([1; 32], &mesh, 1024).unwrap();
        let reopened = decode_product([1; 32], &body).unwrap();
        assert_eq!(reopened.origin, mesh.origin);
        assert_eq!(reopened.geometry, mesh.geometry);
        assert_eq!(reopened.bounds, mesh.bounds);
        assert_eq!(reopened.color, mesh.color);
        assert!(decode_product([2; 32], &body).is_err());
        assert!(decode_product([1; 32], &body[..body.len() - 1]).is_err());
        *body.last_mut().unwrap() ^= 1;
        assert!(decode_product([1; 32], &body).is_err());
        assert!(encode_product([1; 32], &mesh, body.len() as u64 - 1).is_err());
    }
}
