use super::*;
use bevy::{
    asset::RenderAssetUsages,
    mesh::{Indices, PrimitiveTopology},
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    BaseAlpha, BaseGeometry, MeshGeometry, MeshVertex, TextureLayout, WORLD_INDEX_KEY, WorldIndex,
};
use std::{collections::HashSet, path::PathBuf};

pub struct Oak {
    pub geometry: MeshGeometry,
    pub mask: Image,
    pub cutoff: f32,
    pub color: [f32; 3],
}
impl Oak {
    pub fn read(paths: &[PathBuf]) -> Result<Self, Box<dyn std::error::Error>> {
        let mounts = paths
            .iter()
            .map(|p| Mount::packed(p))
            .collect::<Result<Vec<_>, _>>()?;
        let vfs = Vfs::new(mounts);
        let index = WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?;
        let mesh = index
            .meshes
            .iter()
            .find(|m| m.id == "valley-oak-crown")
            .ok_or("missing oak")?;
        let object = index
            .base_objects
            .iter()
            .find(|m| matches!(&m.geometry, BaseGeometry::Mesh { mesh: id } if *id == mesh.id))
            .ok_or("missing oak material")?;
        let BaseAlpha::Mask { cutoff } = object.alpha else {
            return Err("expected masked oak".into());
        };
        let texture = index
            .textures
            .iter()
            .find(|t| Some(t.id.as_str()) == object.base_color_texture.as_deref())
            .ok_or("missing oak texture")?;
        let tail = TextureLayout::new(texture.width, texture.height)
            .and_then(|l| l.tail(0))
            .ok_or("invalid mask layout")?;
        let data = vfs.read_range(&texture.key, tail.range.clone())?;
        let bytes = vfs.read_range(&mesh.key, mesh.range(0).ok_or("missing oak L0")?)?;
        let geometry = mesh.decode_lod(0, &bytes)?;
        if geometry.indices.len() != 2448 || cutoff != 0.45 {
            return Err("unexpected oak source".into());
        }
        Ok(Self {
            geometry,
            mask: raster_image::image_from_tail(tail, data),
            cutoff,
            color: object.color,
        })
    }
}

fn corner(v: &MeshVertex) -> [u32; 5] {
    let [x, y, z] = v.position;
    let [u, w] = v.uv;
    [x, y, z, u, w].map(f32::to_bits)
}
fn mesh(vertices: &[MeshVertex], indices: Vec<u32>) -> Mesh {
    Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    )
    .with_inserted_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vertices.iter().map(|v| v.position).collect::<Vec<_>>(),
    )
    .with_inserted_attribute(
        Mesh::ATTRIBUTE_NORMAL,
        vertices.iter().map(|v| v.normal).collect::<Vec<_>>(),
    )
    .with_inserted_attribute(
        Mesh::ATTRIBUTE_UV_0,
        vertices.iter().map(|v| v.uv).collect::<Vec<_>>(),
    )
    .with_inserted_indices(Indices::U32(indices))
}

pub struct Pair {
    pub original: Mesh,
    pub paired: Mesh,
}

/// Consecutive, unique, reversed flat triangles with identical position/UV corner bits.
pub fn pair(source: &MeshGeometry, indices: &[u32], wrong_back: bool) -> Option<Pair> {
    if source.skin.is_some() || indices.is_empty() || !indices.len().is_multiple_of(6) {
        return None;
    }
    let mut seen = HashSet::new();
    let mut vertices = Vec::with_capacity(indices.len() / 2);
    let mut normals = Vec::with_capacity(vertices.capacity());
    for six in indices.as_chunks::<6>().0 {
        let mut v = [MeshVertex::default(); 6];
        for (dst, i) in v.iter_mut().zip(six) {
            *dst = *source.vertices.get(*i as usize)?;
            if !dst
                .position
                .into_iter()
                .chain(dst.normal)
                .chain(dst.uv)
                .all(f32::is_finite)
            {
                return None;
            }
        }
        let keys = v.each_ref().map(corner);
        let mut unique = [keys[0], keys[1], keys[2]];
        unique.sort_unstable();
        let [a, b, c] = [0, 1, 2].map(|i| Vec3::from(v[i].position).as_dvec3());
        if unique[0] == unique[1]
            || unique[1] == unique[2]
            || !seen.insert(unique)
            || (b - a).cross(c - a).length_squared() == 0.
        {
            return None;
        }
        for side in v.as_chunks::<3>().0 {
            if !side
                .iter()
                .all(|p| p.normal.map(f32::to_bits) == side[0].normal.map(f32::to_bits))
            {
                return None;
            }
        }
        let turn = (0..3).find(|&t| (0..3).all(|i| keys[i] == keys[3 + (t + 3 - i) % 3]))?;
        for i in 0..3 {
            vertices.push(v[i]);
            normals.push(if wrong_back {
                v[i].normal
            } else {
                v[3 + (turn + 3 - i) % 3].normal
            });
        }
    }
    let paired = mesh(
        &vertices,
        (0..u32::try_from(vertices.len()).ok()?).collect(),
    )
    .with_inserted_attribute(BACK_NORMAL, normals);
    Some(Pair {
        original: mesh(&source.vertices, indices.to_vec()),
        paired,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::mesh::VertexAttributeValues;

    fn source() -> MeshGeometry {
        let mut vertices = Vec::new();
        for n in [[0., 0., 1.], [0.6, 0., -0.8]] {
            for p in [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]] {
                vertices.push(MeshVertex {
                    position: p,
                    normal: n,
                    uv: [p[0], p[1]],
                });
            }
        }
        MeshGeometry {
            vertices,
            indices: vec![0, 1, 2, 4, 3, 5],
            skin: None,
        }
    }

    #[test]
    fn preserves_both_authored_normals_and_first_winding() {
        let geometry = source();
        let mesh = pair(&geometry, &geometry.indices, false).unwrap().paired;
        let Some(VertexAttributeValues::Float32x3(back)) = mesh.attribute(BACK_NORMAL) else {
            panic!("missing back normals")
        };
        assert_eq!(back, &vec![[0.6, 0., -0.8]; 3]);
        let Some(VertexAttributeValues::Float32x3(pos)) = mesh.attribute(Mesh::ATTRIBUTE_POSITION)
        else {
            panic!("missing positions")
        };
        assert_eq!(
            pos,
            &geometry.vertices[..3]
                .iter()
                .map(|v| v.position)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            mesh.indices().unwrap().iter().collect::<Vec<_>>(),
            [0, 1, 2]
        );
    }

    #[test]
    fn rejects_changed_mask_seams_ambiguous_or_degenerate_geometry() {
        let mut g = source();
        assert!(pair(&g, &[0, 1, 2, 3, 4, 5], false).is_none());
        assert!(pair(&g, &g.indices.repeat(2), false).is_none());
        g.vertices[4].uv[1] = f32::from_bits(1);
        assert!(pair(&g, &g.indices, false).is_none());
        let mut g = source();
        g.vertices[2].position = [2., 0., 0.];
        g.vertices[5].position = g.vertices[2].position;
        assert!(pair(&g, &g.indices, false).is_none());
    }
}
