use super::*;
use mundus_world::{GrassPatch, Terrain, TerrainSample};

fn grass(
    patches: Vec<GrassPatch>,
    terrain: &Terrain,
    publish: impl FnMut(Mesh, StandardMaterial),
) -> GrassCounts {
    super::grass(
        &GrassPatchIndex::new(patches),
        [[0.; 2], [1.; 2]],
        [0; 2],
        |xz| terrain.surface_at(xz),
        publish,
    )
}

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
fn extreme_densities_share_the_page_candidate_budget_before_sampling() {
    let mut dense = patch();
    dense.density = f32::MAX;
    let mut sizes = vec![];
    let counts = grass(vec![dense.clone(), dense], &terrain(), |mesh, _| {
        sizes.push(mesh.count_vertices());
    });
    assert_eq!(counts.candidates, GRASS_CANDIDATES_PER_PAGE);
    assert_eq!(counts.blades, counts.candidates);
    assert_eq!(counts.meshes, 2);
    assert_eq!(sizes, [GRASS_CANDIDATES_PER_PAGE * 3 / 2; 2]);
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

#[test]
fn only_terrain_overlap_spends_the_grass_budget() {
    let mut outside = patch();
    outside.min = [2.0, 0.0];
    outside.max = [f32::MAX, f32::MAX];
    outside.density = f32::MAX;
    let mut partial = patch();
    partial.min[0] = -1.0e20;
    partial.max[0] = 0.5;
    let counts = grass(vec![outside, partial], &terrain(), |mesh, _| {
        assert_eq!(mesh.count_vertices(), 150);
    });
    assert_eq!(
        (counts.candidates, counts.blades, counts.meshes),
        (50, 50, 1)
    );
}

#[test]
fn unrepresentable_grass_is_counted_and_never_uploaded() {
    let mut terrain = terrain();
    let mut patch = patch();
    for sample in &mut terrain.samples {
        sample.height = f32::MAX;
    }
    for height in [1.0, f32::MAX] {
        patch.blade_height = [height; 2];
        let counts = grass(vec![patch.clone()], &terrain, |_, _| {
            panic!("invalid blade uploaded")
        });
        assert_eq!(counts.unrepresentable, 100);
        assert_eq!(counts.meshes, 0);
    }
    for sample in &mut terrain.samples {
        sample.height = 0.0;
    }
    patch.blade_width = f32::from_bits(1);
    let counts = grass(vec![patch], &terrain, |_, _| {
        panic!("collapsed blade uploaded")
    });
    assert_eq!(counts.unrepresentable, 100);
}

#[test]
fn centimetre_water_faces_have_a_unit_orthogonal_basis_and_large_flow_preserves_phase() {
    use bevy::mesh::VertexAttributeValues;
    let surface = WaterSurface {
        id: "ripple".into(),
        vertices: vec![[1.0, 0.0, 1.0], [1.0, 0.004, 1.01], [1.01, 0.001, 1.0]],
        triangles: vec![[0, 1, 2]],
        color: [1.0; 3],
        opacity: 0.5,
        wave_scale: 3.0,
        flow: [2.0_f32.powi(64), 0.0],
    };
    let (mesh, _, flow) = water(surface).unwrap();
    let normals = mesh
        .attribute(Mesh::ATTRIBUTE_NORMAL)
        .unwrap()
        .as_float3()
        .unwrap();
    let VertexAttributeValues::Float32x4(tangents) =
        mesh.attribute(Mesh::ATTRIBUTE_TANGENT).unwrap()
    else {
        panic!("invalid tangent format")
    };
    for (normal, tangent) in normals.iter().zip(tangents) {
        let n = Vec3::from(*normal);
        let t = Vec4::from(*tangent);
        assert!(n.is_normalized() && n.y > 0.0 && n.z < -0.1);
        assert!(t.truncate().is_normalized() && n.dot(t.truncate()).abs() < 1e-6);
        assert_eq!(t.w, -1.0);
    }
    assert_eq!(flow.uv_transform(1.0).translation.x, 2.0 / 3.0);
}

#[test]
fn cascade_bounds_remain_within_the_viewer_projection_range() {
    use bevy::light::CascadeShadowConfig;
    let mut world = World::new();
    for (authored, expected) in [
        (f32::from_bits(1), crate::portal::MAIN_NEAR),
        (40.0, 40.0),
        (f32::MAX, PerspectiveProjection::default().far),
    ] {
        let sun = Sun {
            direction: [0.0, -1.0, 0.0],
            color: [1.0; 3],
            illuminance: 100.0,
            shadows: true,
            shadow_distance: authored,
        };
        let entity = world.spawn(sunlight(&sun));
        assert_eq!(
            entity.get::<CascadeShadowConfig>().unwrap().bounds.last(),
            Some(&expected)
        );
    }
}
