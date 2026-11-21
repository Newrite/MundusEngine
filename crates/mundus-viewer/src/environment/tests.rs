use super::*;
use mundus_world::{GrassPatch, Terrain, TerrainSample};

#[test]
fn exterior_water_preserves_base_normals_and_filters_all_mip_levels() {
    use bevy::image::ImageFilterMode;

    let legacy = water_normal_image(false, None);
    let exterior = water_normal_image(true, None);
    let size = exterior.texture_descriptor.size;
    assert_eq!(
        (size.width, size.height, size.depth_or_array_layers),
        (64, 64, 1)
    );
    assert_eq!(legacy.texture_descriptor.mip_level_count, 1);
    assert_eq!(exterior.texture_descriptor.mip_level_count, 7);
    assert_eq!(
        exterior.texture_descriptor.usage,
        legacy.texture_descriptor.usage
    );
    assert_eq!(
        exterior.texture_descriptor.format,
        TextureFormat::Rgba8Unorm
    );
    assert_eq!(exterior.asset_usage, RenderAssetUsages::RENDER_WORLD);
    let ImageSampler::Descriptor(sampler) = &exterior.sampler else {
        panic!("water uses a repeat sampler");
    };
    assert_eq!(sampler.address_mode_u, ImageAddressMode::Repeat);
    assert_eq!(sampler.address_mode_v, ImageAddressMode::Repeat);
    assert_eq!(sampler.min_filter, ImageFilterMode::Linear);
    assert_eq!(sampler.mag_filter, ImageFilterMode::Linear);
    assert_eq!(sampler.mipmap_filter, ImageFilterMode::Linear);

    let bytes = exterior.data.as_deref().unwrap();
    let base_bytes = 64 * 64 * 4;
    assert_eq!(legacy.data.as_deref().unwrap(), &bytes[..base_bytes]);
    let first = Vec3::new(0.28 + 0.30, 0.56 - 0.10, 1.0).normalize();
    assert_eq!(
        &bytes[..3],
        &first
            .to_array()
            .map(|c| ((c * 0.5 + 0.5) * 255.0).round() as u8)
    );
    let decode =
        |p: &[u8]| Vec3::from_array([p[0], p[1], p[2]].map(|v| f32::from(v) * (2.0 / 255.0) - 1.0));
    let mean = [0, 4, 64 * 4, 65 * 4]
        .into_iter()
        .map(|i| decode(&bytes[i..]))
        .sum::<Vec3>()
        .normalize();
    assert!(decode(&bytes[base_bytes..]).distance(mean) < 0.016);

    let mut start = 0;
    for side in [64, 32, 16, 8, 4, 2, 1] {
        let end = start + side * side * 4;
        let (texels, remainder) = bytes[start..end].as_chunks::<4>();
        assert!(remainder.is_empty());
        for p in texels {
            let n = decode(p);
            assert!((n.length() - 1.0).abs() < 0.009 && n.z > 0.0);
            assert_eq!(p[3], 255);
        }
        start = end;
    }
    assert_eq!(start, bytes.len());
    assert!(decode(&bytes[start - 4..]).distance(Vec3::Z) < 0.009);
}

#[test]
fn configured_water_blends_independent_periodic_wave_bands() {
    use std::f32::consts::TAU;

    let water = ExteriorWater::default();
    let flat = ExteriorWater {
        broad_wave_slope: 0.0,
        ripple_slope: 0.0,
        ..water
    };
    let (u, v) = (0.21, 0.33);
    assert_eq!(exterior_water_normal(u, v, flat), Vec3::Z);
    let broad = exterior_water_normal(
        u,
        v,
        ExteriorWater {
            ripple_slope: 0.0,
            ..water
        },
    );
    let ripple = exterior_water_normal(
        u,
        v,
        ExteriorWater {
            broad_wave_slope: 0.0,
            ..water
        },
    );
    let full = exterior_water_normal(u, v, water);
    assert!(full.distance(broad) > 0.01 && full.distance(ripple) > 0.01);
    assert!(full.distance(exterior_water_normal(u + TAU, v, water)) < 1e-5);
    assert!(full.distance(exterior_water_normal(u, v + TAU, water)) < 1e-5);

    let image = water_normal_image(false, Some(water));
    assert_eq!((image.width(), image.height()), (128, 128));
    assert_eq!(image.texture_descriptor.mip_level_count, 8);
    assert_eq!(
        image.data.as_ref().unwrap().len(),
        (0..8)
            .map(|level| (128 >> level) * (128 >> level) * 4)
            .sum::<usize>()
    );
}

fn grass(
    patches: Vec<GrassPatch>,
    terrain: &Terrain,
    publish: impl FnMut(Mesh, StandardMaterial),
) -> GrassCounts {
    super::grass(
        &GrassPatchIndex::new(patches),
        [[0.; 2], [1.; 2]],
        [0; 2],
        128,
        false,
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

#[test]
fn opt_in_grass_anchors_repeat_per_blade_and_follow_the_material_mask() {
    let mut patch = patch();
    patch.terrain_materials = vec![7];
    let patches = GrassPatchIndex::new(vec![patch]);
    let counts = super::grass(
        &patches,
        [[0.0; 2], [1.0; 2]],
        [0; 2],
        100,
        true,
        |[x, _]| {
            Some(TerrainSurface {
                height: 0.0,
                material: if x < 0.5 { 7 } else { 2 },
            })
        },
        |mesh, _| {
            let Some(bevy::mesh::VertexAttributeValues::Float32x2(anchors)) =
                mesh.attribute(Mesh::ATTRIBUTE_UV_0)
            else {
                panic!("expected opt-in world-space blade roots");
            };
            let vertices = mesh
                .attribute(Mesh::ATTRIBUTE_POSITION)
                .unwrap()
                .as_float3()
                .unwrap();
            let anchors = anchors.as_chunks::<3>();
            assert!(anchors.1.is_empty());
            for (roots, points) in anchors.0.iter().zip(vertices.as_chunks::<3>().0) {
                assert_eq!(roots, &[roots[0]; 3]);
                assert!(roots[0][0] < 0.5);
                assert!((roots[0][0] - (points[0][0] + points[1][0]) * 0.5).abs() < 1e-6);
                assert!((roots[0][1] - (points[0][2] + points[1][2]) * 0.5).abs() < 1e-6);
            }
        },
    );
    assert!((1..counts.candidates).contains(&counts.blades));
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
fn grass_meshes_split_at_representable_draws_without_losing_the_remainder() {
    for anchors in [false, true] {
        let capacity = super::blade_mesh_batches(usize::MAX, anchors)
            .next()
            .unwrap();
        assert!(u32::try_from(capacity * 3).is_ok());
        assert!(capacity * super::blade_bytes(anchors) <= isize::MAX as usize);
        assert_eq!(
            super::blade_mesh_batches(capacity + 3, anchors).collect::<Vec<_>>(),
            [capacity, 3]
        );
        assert_eq!(super::blade_mesh_batches(0, anchors).next(), None);
    }
}

#[test]
fn reserving_the_rounded_population_preserves_authored_patch_allocation() {
    let mut a = patch();
    a.density = 1.5;
    let mut b = patch();
    b.density = 1.9;
    b.seed += 1;
    let patches = GrassPatchIndex::new(vec![a, b]);
    let terrain = terrain();
    let generate = |limit| {
        let mut batches = Vec::new();
        super::grass(
            &patches,
            [[0.; 2], [1.; 2]],
            [0; 2],
            limit,
            false,
            |xz| terrain.surface_at(xz),
            |mesh, _| batches.push(positions(&mesh).to_vec()),
        );
        batches
    };
    let rounded = generate(3);
    assert_eq!(rounded.iter().map(Vec::len).collect::<Vec<_>>(), [6, 3]);
    assert_eq!(rounded, generate(usize::MAX));
}

#[test]
fn extreme_densities_share_the_page_candidate_budget_before_sampling() {
    let mut dense = patch();
    dense.density = f32::MAX;
    let mut sizes = vec![];
    let counts = grass(vec![dense.clone(), dense], &terrain(), |mesh, _| {
        sizes.push(mesh.count_vertices());
    });
    let limit = 128;
    assert_eq!(counts.candidates, limit);
    assert_eq!(counts.blades, counts.candidates);
    assert_eq!(counts.meshes, 2);
    assert_eq!(sizes, [limit * 3 / 2; 2]);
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
        let entity = world.spawn(sunlight(&sun, ExteriorView::default()));
        assert_eq!(
            entity.get::<CascadeShadowConfig>().unwrap().bounds.last(),
            Some(&expected)
        );
    }
}

#[test]
fn exterior_shadow_cascades_respect_authored_range_and_main_far() {
    use crate::config::ExteriorShadows;

    let shadows = ExteriorShadows::default();
    let exterior = ExteriorView {
        camera_far_meters: Some(4800.0),
        shadows: Some(shadows),
        ..default()
    };
    let bounds = shadow_cascades(6000.0, exterior).bounds;
    assert_eq!(bounds.len(), shadows.cascade_count);
    if shadows.cascade_count > 1 {
        assert_eq!(bounds[0], 40.0);
    }
    assert!(bounds.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(bounds.last(), Some(&4800.0));
    assert_eq!(
        shadow_cascades(4200.0, exterior).bounds.last(),
        Some(&4200.0)
    );
    assert_eq!(shadow_cascades(20.0, exterior).bounds, [20.0]);
    let almost_first = shadows.first_cascade_far_meters.next_up();
    assert_eq!(
        shadow_cascades(almost_first, exterior).bounds,
        [almost_first]
    );

    let legacy = ExteriorView {
        shadows: None,
        ..exterior
    };
    assert_eq!(shadow_cascades(6000.0, legacy).bounds, [10.0, 1000.0]);
}
