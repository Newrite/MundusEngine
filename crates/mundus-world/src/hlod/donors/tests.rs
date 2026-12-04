use std::fs;
use std::path::Path;

use mundus_vfs::{Mount, publish};

use crate::{
    Bounds, LodMaterial, Pose, Primitive, SkinLayout, Space, SpawnPoint, WorldRepresentation,
};

use super::*;

const MODEL: &str = "tree.mesh";
const MASK: &str = "crown.rgba8";
const RECIPE: DonorRecipe<'static> = DonorRecipe {
    name: "planar-donor",
    version: 1,
    profile: "test",
    tier: 1,
};
const TREE: DonorSelection<'static> = DonorSelection {
    base: "tree",
    mesh_lod: 1,
    texture_first_mip: 1,
};
const GRANT: DonorReadGrant = DonorReadGrant {
    max_payload_bytes: 4096,
    max_buffer_bytes: 4096,
};

pub(super) fn world() -> NativeWorld {
    let bounds = Bounds {
        min: [-2.0; 3],
        max: [2.0; 3],
    };
    NativeWorld::test_with_bases(
        crate::WorldIndex {
            version: crate::WORLD_INDEX_FORMAT_VERSION,
            record_bases: Vec::new(),
            representation: WorldRepresentation::Cooked,
            id: "coast".into(),
            spawn: SpawnPoint {
                space: "coast".into(),
                pose: Pose::IDENTITY,
            },
            spaces: vec![Space {
                id: "coast".into(),
                scene: "scene.json".into(),
                bounds,
            }],
            portals: Vec::new(),
            textures: vec![TextureAsset {
                format: crate::TextureFormat::BaseColorSrgb,
                id: "crown".into(),
                key: MASK.into(),
                width: 2,
                height: 2,
            }],
            meshes: vec![MeshAsset {
                tangents: false,
                id: "tree".into(),
                key: MODEL.into(),
                bounds,
                lods: vec![
                    MeshLod {
                        vertices: 3,
                        indices: 6,
                        error: 0.0,
                    },
                    MeshLod {
                        vertices: 3,
                        indices: 3,
                        error: 0.1,
                    },
                ],
                skin: None,
            }],
        },
        vec![BaseObject {
            id: "tree".into(),
            geometry: BaseGeometry::Mesh {
                mesh: "tree".into(),
            },
            color: [0.5, 0.6, 0.7],
            alpha: BaseAlpha::Mask { cutoff: 0.4 },
            normal_texture: None,
            metallic_roughness_texture: None,
            base_color_texture: Some("crown".into()),
            lod_materials: Default::default(),
            origin: None,
        }],
    )
}

pub(super) fn files(root: &Path) {
    let mut model = Vec::new();
    for (z, indices) in [
        (0.0f32, &[0u32, 1, 2, 0, 2, 1][..]),
        (1.0f32, &[0u32, 1, 2][..]),
    ] {
        for [x, y] in [[0.0f32, 0.0], [1.0, 0.0], [0.0, 1.0]] {
            for value in [x, y, z, 0.0, 0.0, 1.0, x, y] {
                model.extend(value.to_le_bytes());
            }
        }
        for index in indices {
            model.extend(index.to_le_bytes());
        }
    }
    fs::write(root.join(MODEL), model).unwrap();
    let mut rgba = vec![17; 16];
    rgba.extend([1, 2, 3, 255]);
    fs::write(root.join(MASK), rgba).unwrap();
}

fn one<'a>(
    vfs: &'a Vfs,
    world: &'a NativeWorld,
    recipe: DonorRecipe<'_>,
    selection: DonorSelection<'_>,
    budget: &mut HlodReadBudget,
) -> ResolvedDonor<'a> {
    let DonorCoverage::Resolved(mut donors) = DonorResolver::new(vfs, world)
        .resolve(DonorMaterial::FullSurface, recipe, [selection], budget)
        .unwrap()
    else {
        panic!("donors unexpectedly uncovered");
    };
    donors.0.pop().unwrap()
}

#[test]
fn packed_fingerprint_and_verified_selected_ranges_have_separate_costs() {
    let temp = tempfile::tempdir().unwrap();
    let loose = temp.path().join("source");
    let packed = temp.path().join("pack");
    fs::create_dir(&loose).unwrap();
    files(&loose);
    publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &packed).unwrap();
    let vfs = Vfs::new(vec![Mount::packed(&packed).unwrap()]);
    let world = world();
    let mut metadata_budget = HlodReadBudget::new(0);
    let input = one(&vfs, &world, RECIPE, TREE, &mut metadata_budget);
    assert_eq!(metadata_budget.used_bytes(), 0);
    assert_eq!(input.mesh().payload.range, 120..228);
    assert_eq!(input.texture().unwrap().tail.range, 16..20);
    assert!(
        input
            .read(DonorReadGrant {
                max_payload_bytes: 247,
                ..GRANT
            })
            .is_err()
    );
    assert!(
        input
            .read(DonorReadGrant {
                max_buffer_bytes: 1,
                ..GRANT
            })
            .is_err()
    );
    let read = input.read(GRANT).unwrap();
    assert_eq!(read.mesh_payload_bytes_read, 228);
    assert_eq!(read.texture_payload_bytes_read, 20);
    assert_eq!(read.geometry.vertices[0].position[2], 1.0);
    assert_eq!(read.geometry.indices, [0, 1, 2]);
    assert_eq!(
        read.texture_tail_rgba8.as_deref(),
        Some(&[1, 2, 3, 255][..])
    );
}

#[test]
fn an_opaque_lod_surface_replaces_the_mask_and_keeps_base_identity() {
    let temp = tempfile::tempdir().unwrap();
    let loose = temp.path().join("source");
    fs::create_dir(&loose).unwrap();
    files(&loose);
    let packed = temp.path().join("pack");
    publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &packed).unwrap();
    let vfs = Vfs::new(vec![Mount::packed(&packed).unwrap()]);
    let mut world = world();
    world.test_edit(|_, bases| {
        bases[0].lod_materials.insert(
            1,
            LodMaterial {
                color: [0.3, 0.5, 0.1],
                alpha: BaseAlpha::Opaque {},
                base_color_texture: None,
                normal_texture: None,
                metallic_roughness_texture: None,
            },
        );
    });
    let mut budget = HlodReadBudget::new(0);
    let far = one(&vfs, &world, RECIPE, TREE, &mut budget);
    assert_eq!(far.base().id, TREE.base);
    assert_eq!(far.material().color, [0.3, 0.5, 0.1]);
    assert!(far.material().alpha.is_opaque());
    assert!(far.texture().is_none());
    let read = far.read(GRANT).unwrap();
    assert_eq!(read.geometry.indices, [0, 1, 2]);
    assert_eq!(read.texture_payload_bytes_read, 0);

    let near = one(
        &vfs,
        &world,
        RECIPE,
        DonorSelection {
            mesh_lod: 0,
            ..TREE
        },
        &mut budget,
    );
    assert_eq!(near.base().id, far.base().id);
    assert_eq!(near.material().alpha, BaseAlpha::Mask { cutoff: 0.4 });
    assert_eq!(near.texture().unwrap().asset.id, "crown");
    assert_ne!(far.material_fingerprint(), near.material_fingerprint());
}

#[test]
fn winning_texture_and_recipe_invalidate_independently_of_geometry() {
    let temp = tempfile::tempdir().unwrap();
    let overlay = temp.path().join("overlay");
    fs::create_dir(&overlay).unwrap();
    files(temp.path());
    let base = Mount::loose(temp.path()).unwrap();
    let vfs = Vfs::new(vec![base.clone()]);
    let world = world();
    let mut budget = HlodReadBudget::new(4096);
    let original = one(&vfs, &world, RECIPE, TREE, &mut budget);
    assert_eq!(budget.used_bytes(), 248);
    let mut override_texture = fs::read(temp.path().join(MASK)).unwrap();
    override_texture[19] = 33;
    fs::write(overlay.join(MASK), &override_texture).unwrap();
    let overridden = Vfs::new(vec![base, Mount::loose(&overlay).unwrap()]);
    let current = one(&overridden, &world, RECIPE, TREE, &mut budget);
    assert_eq!(
        original.geometry_fingerprint(),
        current.geometry_fingerprint()
    );
    assert_ne!(
        original.material_fingerprint(),
        current.material_fingerprint()
    );
    assert_ne!(original.build_fingerprint(), current.build_fingerprint());
    assert_eq!(
        current.read(GRANT).unwrap().texture_tail_rgba8.unwrap()[3],
        33
    );
    let other_recipe = one(
        &overridden,
        &world,
        DonorRecipe {
            profile: "other",
            tier: 2,
            ..RECIPE
        },
        TREE,
        &mut budget,
    );
    assert_eq!(
        current.geometry_fingerprint(),
        other_recipe.geometry_fingerprint()
    );
    assert_eq!(
        current.material_fingerprint(),
        other_recipe.material_fingerprint()
    );
    assert_ne!(
        current.build_fingerprint(),
        other_recipe.build_fingerprint()
    );
    override_texture[19] = 0;
    fs::write(overlay.join(MASK), override_texture).unwrap();
    assert!(
        current
            .read(GRANT)
            .unwrap_err()
            .to_string()
            .contains("changed after resolution")
    );
}

#[test]
fn unsupported_members_withhold_the_entire_roster_without_payload_reads() {
    let mut world = world();
    let tree = world.bases()[0].clone();
    world.test_edit(|header, bases| {
        bases.extend([
            BaseObject {
                id: "blend".into(),
                alpha: BaseAlpha::Blend { opacity: 0.4 },
                ..tree.clone()
            },
            BaseObject {
                id: "cutout".into(),
                normal_texture: None,
                metallic_roughness_texture: None,
                base_color_texture: None,
                ..tree.clone()
            },
            BaseObject {
                id: "primitive".into(),
                geometry: BaseGeometry::Primitive {
                    primitive: Primitive::Box { size: [1.0; 3] },
                },
                ..tree.clone()
            },
            BaseObject {
                id: "skinned".into(),
                geometry: BaseGeometry::Mesh {
                    mesh: "skinned".into(),
                },
                ..tree
            },
        ]);
        let mut skinned = header.meshes[0].clone();
        skinned.id = "skinned".into();
        skinned.skin = Some(SkinLayout {
            joint_count: 1,
            rig_bytes: 1,
            palette_translation_bound: 0.0,
        });
        header.meshes.push(skinned);
    });
    let mut budget = HlodReadBudget::new(0);
    let vfs = Vfs::new(Vec::new());
    let roster = [
        TREE,
        DonorSelection {
            base: "blend",
            ..TREE
        },
        DonorSelection {
            base: "cutout",
            ..TREE
        },
        DonorSelection {
            base: "primitive",
            ..TREE
        },
        DonorSelection {
            base: "skinned",
            ..TREE
        },
        DonorSelection {
            texture_first_mip: 2,
            ..TREE
        },
        DonorSelection {
            mesh_lod: 2,
            ..TREE
        },
    ];
    let DonorCoverage::Uncovered(uncovered) = DonorResolver::new(&vfs, &world)
        .resolve(DonorMaterial::FullSurface, RECIPE, roster, &mut budget)
        .unwrap()
    else {
        panic!("partial roster was accepted");
    };
    assert_eq!(
        uncovered
            .iter()
            .map(|donor| donor.reason)
            .collect::<Vec<_>>(),
        [
            UncoveredReason::Blended,
            UncoveredReason::MaskWithoutTexture,
            UncoveredReason::Primitive,
            UncoveredReason::Skinned,
            UncoveredReason::MissingTextureMip,
            UncoveredReason::MissingMeshLod,
        ],
    );
    assert_eq!(budget.used_bytes(), 0);
}

#[test]
fn replacing_a_surface_map_rekeys_the_material_without_changing_geometry() {
    let temp = tempfile::tempdir().unwrap();
    files(temp.path());
    let path = temp.path().join("surface.rgba8");
    let mut world = world();
    world.test_edit(|header, bases| {
        header.textures.push(TextureAsset {
            id: "surface".into(),
            key: "surface.rgba8".into(),
            format: crate::TextureFormat::MetallicRoughness,
            width: 1,
            height: 1,
        });
        bases[0].metallic_roughness_texture = Some("surface".into());
    });
    let fingerprint = |value| {
        fs::write(&path, [0, value, 90, 255]).unwrap();
        let vfs = Vfs::new(vec![Mount::loose(temp.path()).unwrap()]);
        let donor = one(&vfs, &world, RECIPE, TREE, &mut HlodReadBudget::new(4096));
        let DonorCoverage::Resolved(compact) = DonorResolver::new(&vfs, &world)
            .resolve(
                DonorMaterial::Albedo,
                RECIPE,
                [TREE],
                &mut HlodReadBudget::new(228 + 20),
            )
            .unwrap()
        else {
            panic!("valid compact albedo donor")
        };
        (
            donor.geometry_fingerprint(),
            donor.material_fingerprint(),
            compact.inputs()[0].build_fingerprint(),
        )
    };
    let a = fingerprint(0);
    let b = fingerprint(255);
    assert_eq!(a.0, b.0);
    assert_ne!(a.1, b.1);
    assert_eq!(a.2, b.2);
}
