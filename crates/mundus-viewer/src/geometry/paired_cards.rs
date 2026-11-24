use mundus_world::MeshGeometry;
use std::{collections::BTreeMap, sync::Arc};

type Corner = [u32; 5];

fn cyclic(a: Corner, b: Corner, c: Corner) -> [Corner; 3] {
    [a, b, c].min([b, c, a]).min([c, a, b])
}

// The stock rigid masked shadow shader uses position for depth and UV0 for
// texture coverage. Normals still belong to the unchanged original vertex
// stream, but this depth-only shader does not use them for either quantity.
pub(crate) fn indices(geometry: &MeshGeometry) -> Option<Arc<[u32]>> {
    if geometry.skin.is_some()
        || geometry.indices.is_empty()
        || !geometry.indices.len().is_multiple_of(6)
    {
        return None;
    }
    let mut orientation = BTreeMap::new();
    let mut keep = Vec::with_capacity(geometry.indices.len() / 2);
    let corner = |i: u32| {
        let v = geometry.vertices.get(i as usize)?;
        let [x, y, z] = v.position;
        let [u, w] = v.uv;
        let c = [x, y, z, u, w];
        c.iter().all(|x| x.is_finite()).then(|| c.map(f32::to_bits))
    };
    for &[i, j, k] in geometry.indices.as_chunks::<3>().0 {
        let (a, b, c) = (corner(i)?, corner(j)?, corner(k)?);
        if a == b || b == c || c == a {
            return None;
        }
        let f = cyclic(a, b, c);
        let r = cyclic(a, c, b);
        let entry = orientation.entry(f.min(r)).or_insert(0u8);
        let side = if f < r { 1 } else { 2 };
        if *entry & side != 0 {
            return None;
        }
        if *entry == 0 {
            keep.extend([i, j, k]);
        }
        *entry |= side;
    }
    (orientation.values().all(|&s| s == 3)).then(|| keep.into())
}

pub(crate) fn index_digest(indices: &[u32]) -> blake3::Hash {
    let mut digest = blake3::Hasher::new();
    let (blocks, tail) = indices.as_chunks::<256>();
    for block in blocks {
        digest.update(block.map(u32::to_le_bytes).as_flattened());
    }
    for index in tail {
        digest.update(&index.to_le_bytes());
    }
    digest.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_world::MeshVertex;

    fn pair() -> MeshGeometry {
        let mut vertices = Vec::new();
        for n in [1., -1.] {
            for (position, uv) in [
                ([0., 0., 0.], [0., 0.]),
                ([1., 0., 0.], [1., 0.]),
                ([0., 1., 0.], [0., 1.]),
            ] {
                vertices.push(MeshVertex {
                    position,
                    normal: [0., 0., n],
                    uv,
                });
            }
        }
        MeshGeometry {
            tangents: Vec::new(),
            vertices,
            indices: vec![0, 1, 2, 4, 3, 5],
            skin: None,
        }
    }

    #[test]
    fn batches_preserve_the_little_endian_index_digest() {
        let indices = (0_u32..777).collect::<Vec<_>>();
        let bytes = indices
            .iter()
            .flat_map(|index| index.to_le_bytes())
            .collect::<Vec<_>>();
        assert_eq!(index_digest(&indices), blake3::hash(&bytes));
    }

    #[test]
    fn opposite_faces_match_at_exact_mask_uvs_across_vertex_and_index_seams() {
        assert_eq!(&*indices(&pair()).unwrap(), &[0, 1, 2]);
        let mut g = pair();
        g.vertices[3].uv[0] = f32::from_bits(1);
        assert!(indices(&g).is_none());
        g = pair();
        g.vertices[3].position[0] = f32::from_bits(1);
        assert!(indices(&g).is_none());
    }

    #[test]
    fn ambiguous_winding_extra_faces_and_incomplete_pairs_keep_original() {
        for list in [
            vec![0, 1, 2, 3, 4, 5],
            vec![0, 1, 2],
            vec![0, 1, 2, 4, 3, 5, 0, 1, 2, 4, 3, 5],
            vec![0, 0, 2, 2, 0, 0],
            vec![0, 1, 42, 42, 1, 0],
        ] {
            let mut geometry = pair();
            geometry.indices = list;
            assert!(indices(&geometry).is_none());
        }
    }
}
