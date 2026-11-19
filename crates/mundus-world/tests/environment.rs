use std::fs;
use std::io;
use std::path::Path;

use mundus_world::{
    SpaceScene, Terrain, TerrainSample, TerrainSurface, USER_LAYER_KEY, WORLD_INDEX_KEY,
    WorldError, WorldIndex, cook_to,
};
use serde_json::{Value, json};

fn source(key: &str) -> io::Result<Vec<u8>> {
    fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../data/portal-lab")
            .join(key),
    )
}

fn authored_scene() -> (WorldIndex, Value) {
    let index = WorldIndex::from_bytes(&source(WORLD_INDEX_KEY).unwrap()).unwrap();
    let bytes = source(&index.space("courtyard").unwrap().scene).unwrap();
    (index, serde_json::from_slice(&bytes).unwrap())
}

#[test]
fn rejects_v2_index_scene_and_sparse_layer() {
    let (index, scene) = authored_scene();
    let mut old_index = serde_json::to_value(&index).unwrap();
    old_index["version"] = json!(2);
    assert!(matches!(
        WorldIndex::from_bytes(&serde_json::to_vec(&old_index).unwrap()).unwrap_err(),
        WorldError::Version { found: 2, .. }
    ));
    let mut old_scene = scene;
    let fields = old_scene.as_object_mut().unwrap();
    for field in ["sun", "water_surfaces", "grass_patches"] {
        fields.remove(field);
    }
    fields.insert("version".to_owned(), json!(2));
    assert!(matches!(
        SpaceScene::from_bytes(&serde_json::to_vec(&old_scene).unwrap()).unwrap_err(),
        WorldError::Version { found: 2, .. }
    ));
    let error = cook_to(
        |key| {
            if key == USER_LAYER_KEY {
                return Ok(serde_json::to_vec(&json!({
                    "version": 2, "world": "portal-lab", "portals": [],
                    "placements": [], "terrain_samples": []
                }))
                .unwrap());
            }
            source(key)
        },
        |_, _| panic!("an outdated layer must fail before staging"),
        |_, _| panic!("an outdated layer must fail before staging"),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        WorldError::Resource { key, source }
            if key == USER_LAYER_KEY && matches!(*source, WorldError::Version { found: 2, .. })
    ));
}

#[test]
fn rejects_invalid_environment_records_and_out_of_bounds_geometry() {
    let (index, base) = authored_scene();
    for (path, value, message) in [
        ("/sun/direction", json!([0.0, 0.0, 0.0]), "sun"),
        ("/sun/shadow_distance", json!(-1.0), "sun"),
        ("/water_surfaces/0/vertices", json!([]), "water surface"),
        ("/water_surfaces/0/triangles/0", json!([0, 2, 1]), "upward"),
        ("/water_surfaces/0/triangles/0", json!([0, 0, 1]), "upward"),
        ("/water_surfaces/0/triangles/0", json!([0, 1, 300]), "index"),
        ("/water_surfaces/0/flow/0", json!(1.0e40), "water surface"),
        ("/water_surfaces/0/opacity", json!(1.2), "water surface"),
        ("/grass_patches/0/density", json!(0.0), "grass patch"),
        (
            "/grass_patches/0/blade_height",
            json!([0.4, 0.1]),
            "grass patch",
        ),
        ("/grass_patches/0/blade_width", json!(-0.1), "grass patch"),
        ("/grass_patches/0/min/0", json!(9.0), "grass patch"),
    ] {
        let mut invalid = base.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        let error = SpaceScene::from_bytes(&serde_json::to_vec(&invalid).unwrap()).unwrap_err();
        assert!(error.to_string().contains(message), "{path}: {error}");
    }
    for (path, value, message) in [
        (
            "/water_surfaces/0/vertices/0/1",
            json!(8.0),
            "water surface",
        ),
        ("/grass_patches/0/max/0", json!(12.0), "grass patch"),
    ] {
        let mut invalid = base.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        let scene = SpaceScene::from_bytes(&serde_json::to_vec(&invalid).unwrap()).unwrap();
        let error = index.check_scene(&scene).unwrap_err();
        assert!(error.to_string().contains(message), "{path}: {error}");
    }
    for field in ["water_surfaces", "grass_patches"] {
        let mut invalid = base.clone();
        let records = invalid[field].as_array_mut().unwrap();
        records.push(records[0].clone());
        let error = SpaceScene::from_bytes(&serde_json::to_vec(&invalid).unwrap()).unwrap_err();
        assert!(error.to_string().contains("duplicate"), "{field}: {error}");
    }
    let mut large = base;
    large["grass_patches"][0]["density"] = json!(1.0e37);
    let scene = SpaceScene::from_bytes(&serde_json::to_vec(&large).unwrap()).unwrap();
    index.check_scene(&scene).unwrap();
}

#[test]
fn samples_the_mesh_triangles_and_resolves_material_ties_in_winding_order() {
    let terrain = Terrain {
        origin: [0.0, 0.0],
        spacing: 1.0,
        dimensions: [2, 2],
        samples: [(0.0, 1), (4.0, 3), (2.0, 2), (12.0, 4)]
            .map(|(height, material)| TerrainSample { height, material })
            .to_vec(),
    };
    for (point, height, material) in [
        ([0.25, 0.25], 1.5, 1),
        ([0.75, 0.75], 7.5, 4),
        ([0.5, 0.5], 3.0, 2),
        ([1.0, 0.5], 8.0, 3),
        ([1.0, 1.0], 12.0, 4),
    ] {
        assert_eq!(
            terrain.surface_at(point),
            Some(TerrainSurface { height, material })
        );
    }
    for outside in [
        [-0.01, 0.5],
        [1.01, 0.5],
        [0.5, f32::NAN],
        [f32::INFINITY, 0.5],
    ] {
        assert_eq!(terrain.surface_at(outside), None);
    }

    let distant = Terrain {
        origin: [10_000_000.0, 0.0],
        spacing: 1.6,
        ..terrain
    };
    assert_eq!(distant.sample_position([1, 0]).unwrap()[0], 10_000_002.0);
    assert_eq!(
        distant.surface_at([10_000_001.0, 0.0]),
        Some(TerrainSurface {
            height: 2.0,
            material: 1
        })
    );
}
