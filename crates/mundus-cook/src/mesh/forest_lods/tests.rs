use std::sync::Arc;

use mundus_world::hlod::forest_geometry::{
    FAR_FOREST_LEVELS, FOREST_SPATIAL_BANDS_KEY, ForestGeometry,
};
use mundus_world::hlod::node_packet::tier::NodeTierBinding;
use mundus_world::{
    Bounds, Pose, RecordBase, Space, SpawnPoint, TextureAsset, TextureFormat,
    records_native::authoring::{AuthoredGeometry, AuthoredMaterial, NativeAuthoring},
};

use super::*;

#[test]
fn spatial_tiers_share_one_unchanged_lod_when_simplification_cannot_save_triangles() {
    let directory = tempfile::tempdir().unwrap();
    let staged = directory.path().join("source");
    let source_pack = directory.path().join("source-pack");
    let far_pack = directory.path().join("far-pack");
    let recipe_key = "settings/test-far-lods.json";
    let source_mesh_key = "crown.mesh";
    let roughness_key = "crown-roughness.rgba8";
    let bounds = Bounds {
        min: [-1.0; 3],
        max: [1.0; 3],
    };
    let mut mesh = MeshAsset {
        id: "crown".into(),
        key: source_mesh_key.into(),
        bounds,
        lods: Vec::new(),
        skin: None,
        tangents: false,
    };
    let mut geometry = MeshGeometry {
        vertices: [[-1.0, -1.0, 0.0], [1.0, -1.0, 0.0], [0.0, 1.0, 0.0]]
            .into_iter()
            .zip([[0.0, 0.0], [1.0, 0.0], [0.5, 1.0]])
            .map(|(position, uv)| MeshVertex {
                position,
                uv,
                normal: [0.0, 0.0, 1.0],
            })
            .collect(),
        indices: Vec::new(),
        tangents: Vec::new(),
        skin: None,
    };
    let mut bytes = Vec::new();
    let indices = [0, 1, 2, 2, 1, 0, 0, 1, 2];
    for (level, count) in [9, 6, 3].into_iter().enumerate() {
        geometry.indices = indices[..count].to_vec();
        mesh.lods.push(lod(&geometry, level as f32 / 8.0).unwrap());
        write_geometry(&mut bytes, &geometry).unwrap();
    }
    write_staged(&staged, source_mesh_key, &bytes).unwrap();
    let color = [0.3, 0.5, 0.2];
    let mut world = WorldIndex {
        version: mundus_world::WORLD_INDEX_FORMAT_VERSION,
        record_bases: Vec::new(),
        representation: WorldRepresentation::Cooked,
        id: "grove".into(),
        spawn: SpawnPoint {
            space: "grove".into(),
            pose: Pose::IDENTITY,
        },
        spaces: vec![Space {
            id: "grove".into(),
            bounds,
            scene: "scene.json".into(),
        }],
        portals: Vec::new(),
        textures: vec![
            TextureAsset {
                id: "mask".into(),
                key: "mask.rgba8".into(),
                width: 1,
                height: 1,
                format: TextureFormat::BaseColorSrgb,
            },
            TextureAsset {
                id: "crown-roughness".into(),
                key: roughness_key.into(),
                width: 1,
                height: 1,
                format: TextureFormat::MetallicRoughness,
            },
        ],
        meshes: vec![mesh],
    };
    let mut records = NativeAuthoring::new("test.grove".parse().unwrap(), None).unwrap();
    let mask = records.texture("mask", &world.textures[0]).unwrap();
    let roughness = records.texture("roughness", &world.textures[1]).unwrap();
    let stock = records
        .material(
            "tree",
            AuthoredMaterial {
                alpha: BaseAlpha::Mask { cutoff: 0.45 },
                base_color_texture: Some(mask),
                ..Default::default()
            },
        )
        .unwrap();
    let tier = records
        .material(
            "tree-far",
            AuthoredMaterial {
                color,
                metallic_roughness_texture: Some(roughness),
                ..Default::default()
            },
        )
        .unwrap();
    let definition = records
        .object(
            "tree",
            AuthoredGeometry::Mesh(source_mesh_key.into()),
            stock,
            &BTreeMap::from([(2, tier)]),
        )
        .unwrap();
    world.record_bases.push(RecordBase {
        id: "tree".into(),
        definition,
        origin: None,
    });
    records.write(&staged, false).unwrap();
    write_staged(
        &staged,
        WORLD_INDEX_KEY,
        &serde_json::to_vec(&world).unwrap(),
    )
    .unwrap();
    write_staged(&staged, "mask.rgba8", &[20, 100, 15, 242]).unwrap();
    write_staged(&staged, roughness_key, &[0, 128, 0, 255]).unwrap();
    write_staged(
        &staged,
        recipe_key,
        br#"{
            "version":2,
            "world":"grove",
            "profile":"far",
            "assets":[{"base":"tree","components":[3,2,1]}],
            "limits":{
                "max_assets":16,"max_components_per_asset":16,"max_triangles_per_asset":32,
                "source_bytes":1048576,"world_bytes":1048576,"analysis_bytes_per_asset":1048576,
                "staged_bytes":1048576,"write_bytes":1048576
            }
        }"#,
    )
    .unwrap();
    let loose = Vfs::new(vec![Mount::loose(&staged).unwrap()]);
    crate::records::stage_authored_fixture(&loose, &staged);
    mundus_vfs::publish(&loose, &source_pack).unwrap();
    let source = Mount::packed(&source_pack).unwrap();
    cook(&Vfs::new(vec![source.clone()]), recipe_key, &far_pack).unwrap();
    let far = Mount::packed(&far_pack).unwrap();
    let vfs = Arc::new(Vfs::new(vec![source.clone(), far.clone()]));
    let world = crate::records::cooked_world_view(&vfs, &Arc::new(world)).unwrap();
    let forest = ForestGeometry::open(vfs.clone(), world.clone(), "far", recipe_key, 1 << 20)
        .unwrap()
        .unwrap();

    let asset = forest.variant("tree", HlodLevel::Cell256).unwrap().asset;
    let binding = NodeTierBinding {
        mesh: asset.mesh.id.clone(),
        variant_lod: 0,
        mesh_body: asset.mesh_body.resource().into(),
        material: asset.source_material,
        indices: std::num::NonZeroU32::new(3).unwrap(),
    };
    assert!(std::ptr::eq(
        forest.asset_for_binding(&binding).unwrap(),
        asset
    ));
    let mut stale = binding.clone();
    stale.material[0] ^= 1;
    assert!(forest.asset_for_binding(&stale).is_none());
    let mut stale = binding;
    stale.mesh_body.digest[0] ^= 1;
    assert!(forest.asset_for_binding(&stale).is_none());

    let mut expected_bytes = Vec::new();
    write_geometry(&mut expected_bytes, &geometry).unwrap();
    for level in FAR_FOREST_LEVELS {
        let variant = forest.variant("tree", level).unwrap();
        assert_eq!(variant.asset.mesh.lods.len(), 1);
        assert_eq!(variant.asset.color, color);
        assert!(variant.asset.alpha.is_opaque());
        assert!(variant.asset.texture.is_none());
        assert_eq!(variant.level.variant_lod, 0);
        assert_eq!(variant.level.triangles, 1);
        assert_eq!(variant.level.coverage.worst_iou_with_source_lod2, 1.0);
        assert_eq!(vfs.read(&variant.asset.mesh.key).unwrap(), expected_bytes);
    }

    let material_override = directory.path().join("material-override");
    let material_pack = directory.path().join("material-pack");
    write_staged(&material_override, roughness_key, &[0, 129, 0, 255]).unwrap();
    mundus_vfs::publish(
        &Vfs::new(vec![Mount::loose(&material_override).unwrap()]),
        &material_pack,
    )
    .unwrap();
    let changed_material = Arc::new(Vfs::new(vec![
        source.clone(),
        far.clone(),
        Mount::packed(&material_pack).unwrap(),
    ]));
    assert!(matches!(
        ForestGeometry::open(changed_material, world.clone(), "far", recipe_key, 1 << 20),
        Err(mundus_world::WorldError::Invalid(reason)) if reason == "stale forest geometry donor tree"
    ));

    let overlay_root = directory.path().join("new-policy");
    let overlay_pack = directory.path().join("new-policy-pack");
    let manifest_key = "forest-geometry/grove/far/index.json";
    let mut obsolete = ForestGeometryManifest::decode(&vfs.read(manifest_key).unwrap()).unwrap();
    obsolete.version = FOREST_GEOMETRY_VERSION - 1;
    write_staged(
        &overlay_root,
        manifest_key,
        &serde_json::to_vec(&obsolete).unwrap(),
    )
    .unwrap();
    write_staged(
        &overlay_root,
        FOREST_SPATIAL_BANDS_KEY,
        include_bytes!(
            "../../../../../data/coastal-forest-tiers/settings/forest-spatial-bands.json"
        ),
    )
    .unwrap();
    mundus_vfs::publish(
        &Vfs::new(vec![Mount::loose(&overlay_root).unwrap()]),
        &overlay_pack,
    )
    .unwrap();
    let mounts = [source, far, Mount::packed(&overlay_pack).unwrap()];
    let changed = Arc::new(Vfs::new(mounts.to_vec()));
    assert!(matches!(
        ForestGeometry::open(changed, world, "far", recipe_key, 1 << 20),
        Err(mundus_world::WorldError::Version { .. }),
    ));
    let private_pack = directory.path().join("private-far");
    let repaired = reconcile(&mounts, recipe_key, &private_pack, 1 << 20, || true).unwrap();
    assert_eq!(repaired.rebuilt_assets, ["tree"]);
    let manifest =
        ForestGeometryManifest::decode(&repaired.vfs.read(manifest_key).unwrap()).unwrap();
    assert_eq!(manifest.version, FOREST_GEOMETRY_VERSION);
    assert_eq!(
        manifest.distance_bands,
        forest_distance_bands(&repaired.vfs)
            .unwrap()
            .map(|(body, _)| body)
    );
    assert_eq!(
        reconcile(&mounts, recipe_key, &private_pack, 1 << 20, || true)
            .unwrap()
            .reused_assets,
        1
    );

    let old_private_stage = directory.path().join("old-private-far");
    let retired_key = "forest-geometry/grove/far/retired.mesh";
    let old_marker = serde_json::json!({"version": FOREST_GEOMETRY_VERSION - 1});
    write_staged(
        &old_private_stage,
        manifest_key,
        &serde_json::to_vec(&old_marker).unwrap(),
    )
    .unwrap();
    write_staged(&old_private_stage, retired_key, &expected_bytes).unwrap();
    mundus_vfs::publish(
        &Vfs::new(vec![Mount::loose(&old_private_stage).unwrap()]),
        &private_pack,
    )
    .unwrap();
    let rebuilt = reconcile(&mounts, recipe_key, &private_pack, 1 << 20, || true).unwrap();
    assert_eq!(rebuilt.rebuilt_assets, ["tree"]);
    assert_eq!(rebuilt.manifest, repaired.manifest);
    let private = Vfs::new(vec![Mount::packed(&private_pack).unwrap()]);
    assert_eq!(
        private.keys().unwrap(),
        [manifest_key, "forest-geometry/grove/far/tree.mesh"]
    );
}
