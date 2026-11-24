use std::{collections::HashMap, error::Error};

use bevy_mikktspace::{Geometry, TangentSpace};
use mundus_world::{MeshGeometry, MeshVertex};

struct Corners<'a> {
    mesh: &'a MeshGeometry,
    tangents: Vec<Option<[f32; 4]>>,
}

impl Corners<'_> {
    fn vertex(&self, face: usize, corner: usize) -> &MeshVertex {
        &self.mesh.vertices[self.mesh.indices[face * 3 + corner] as usize]
    }
}

impl Geometry for Corners<'_> {
    fn num_faces(&self) -> usize {
        self.mesh.indices.len() / 3
    }
    fn num_vertices_of_face(&self, _: usize) -> usize {
        3
    }
    fn position(&self, face: usize, corner: usize) -> [f32; 3] {
        self.vertex(face, corner).position
    }
    fn normal(&self, face: usize, corner: usize) -> [f32; 3] {
        self.vertex(face, corner).normal
    }
    fn tex_coord(&self, face: usize, corner: usize) -> [f32; 2] {
        self.vertex(face, corner).uv
    }
    fn set_tangent(&mut self, tangent: Option<TangentSpace>, face: usize, corner: usize) {
        self.tangents[face * 3 + corner] = tangent.map(|frame| {
            let [x, y, z, w] = frame.tangent_encoded();
            // Bevy uses the opposite bitangent sign from MikkTSpace.
            [x, y, z, -w]
        });
    }
}

/// Preserve distinct frames on mirrored UV islands even if their source vertices coincide.
pub(super) fn generate(mesh: &mut MeshGeometry) -> Result<(), Box<dyn Error>> {
    let mut corners = Corners {
        mesh,
        tangents: vec![None; mesh.indices.len()],
    };
    bevy_mikktspace::generate_tangents(&mut corners)?;
    let frames = corners.tangents;
    let mut remap = HashMap::new();
    mesh.tangents.resize(mesh.vertices.len(), [0.; 4]);
    for (index, tangent) in mesh.indices.iter_mut().zip(frames) {
        let tangent = tangent.ok_or("normal-mapped mesh contains an undefined tangent frame")?;
        let src = *index as usize;
        let key = (*index, tangent.map(f32::to_bits));
        if let Some(mapped) = remap.get(&key) {
            *index = *mapped;
            continue;
        }
        if mesh.tangents[src][3] == 0. {
            mesh.tangents[src] = tangent;
        } else {
            *index = u32::try_from(mesh.vertices.len())?;
            mesh.vertices.push(mesh.vertices[src]);
            mesh.tangents.push(tangent);
            if let Some(skin) = &mut mesh.skin {
                skin.influences.push(skin.influences[src]);
            }
        }
        remap.insert(key, *index);
    }
    Ok(())
}
