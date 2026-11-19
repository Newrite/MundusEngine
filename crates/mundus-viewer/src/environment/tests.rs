use super::*;
use mundus_world::TerrainSample;

fn patch() -> GrassPatch {
    GrassPatch {
        id: "meadow".into(),
        min: [0.0; 2],
        max: [1.0; 2],
        density: 100.0,
        seed: 123,
        blade_height: [0.12, 0.25],
        blade_width: 0.04,
        color: [0.1, 0.4, 0.2],
        terrain_materials: vec![],
    }
}

fn terrain() -> Terrain {
    Terrain {
        origin: [0.0; 2],
        spacing: 1.0,
        dimensions: [2, 2],
        samples: [(0.0, 1), (2.0, 2), (1.0, 1), (4.0, 2)]
            .map(|(height, material)| TerrainSample { height, material })
            .to_vec(),
    }
}

fn positions(mesh: &Mesh) -> &[[f32; 3]] {
    mesh.attribute(Mesh::ATTRIBUTE_POSITION)
        .unwrap()
        .as_float3()
        .unwrap()
}

fn roots(terrain: &Terrain, patch: GrassPatch) -> Vec<Vec3> {
    let mut roots = Vec::new();
    let counts = grass(vec![patch], terrain, |mesh, _| {
        for blade in positions(&mesh).as_chunks::<3>().0 {
            let root = (Vec3::from(blade[0]) + Vec3::from(blade[1])) * 0.5;
            assert!((root.y - terrain.surface_at([root.x, root.z]).unwrap().height).abs() < 1e-5);
            roots.push(root);
        }
    });
    assert_eq!(counts.blades, roots.len());
    roots
}

#[test]
fn deterministic_grass_follows_surface_and_material_edits() {
    let mut terrain = terrain();
    let mut patch = patch();
    let all = roots(&terrain, patch.clone());
    assert_eq!(all.len(), 100);
    assert_eq!(all, roots(&terrain, patch.clone()));
    patch.terrain_materials.push(1);
    let accepted = roots(&terrain, patch.clone());
    assert!(!accepted.is_empty() && accepted.len() < all.len());
    assert_eq!(
        accepted,
        all.iter()
            .copied()
            .filter(|p| terrain.surface_at([p.x, p.z]).unwrap().material == 1)
            .collect::<Vec<_>>()
    );

    for sample in &mut terrain.samples {
        sample.height += 1.0;
        sample.material = 2;
    }
    assert!(roots(&terrain, patch.clone()).is_empty());
    patch.terrain_materials.clear();
    let edited = roots(&terrain, patch);
    assert_eq!(edited.len(), all.len());
    for (old, new) in all.iter().zip(edited) {
        assert_eq!(old.x, new.x);
        assert_eq!(old.z, new.z);
        assert!((old.y + 1.0 - new.y).abs() < 1e-5);
    }
}

#[test]
fn extreme_densities_share_the_room_candidate_budget_before_sampling() {
    let mut dense = patch();
    dense.density = f32::MAX;
    let mut sizes = vec![];
    let counts = grass(vec![dense.clone(), dense], &terrain(), |mesh, _| {
        sizes.push(mesh.count_vertices());
    });
    assert_eq!(counts.candidates, GRASS_CANDIDATES_PER_ROOM);
    assert_eq!(counts.blades, counts.candidates);
    assert_eq!(counts.meshes, 2);
    assert_eq!(sizes, [GRASS_CANDIDATES_PER_ROOM * 3 / 2; 2]);
}

#[test]
fn sloped_water_keeps_authored_triangles_and_wraps_uv_motion() {
    let surface = WaterSurface {
        id: "run".into(),
        vertices: vec![[5.0, 0.4, 1.0], [5.0, 0.6, 3.0], [8.0, 0.6, 3.0]],
        triangles: vec![[0, 1, 2]],
        color: [0.1, 0.3, 0.4],
        opacity: 0.65,
        flow: [1.0, -0.5],
        wave_scale: 2.0,
    };
    let (mesh, material, flow) = water(surface.clone()).unwrap();
    assert_eq!(positions(&mesh), surface.vertices);
    assert_eq!(
        mesh.indices().unwrap().iter().collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert!(mesh.contains_attribute(Mesh::ATTRIBUTE_TANGENT));
    assert_eq!(material.alpha_mode, AlphaMode::Blend);
    assert_eq!(material.base_color.alpha(), surface.opacity);
    assert_eq!(flow.uv_transform(0.0), Affine2::IDENTITY);
    assert_eq!(flow.uv_transform(1.0).translation, Vec2::new(0.5, 0.25));
    assert_eq!(flow.uv_transform(4.0), flow.uv_transform(0.0));

    let mut unrepresentable = surface;
    unrepresentable.wave_scale = f32::from_bits(1);
    assert!(matches!(water(unrepresentable), Err(e) if e.contains("GPU UV range")));
}
