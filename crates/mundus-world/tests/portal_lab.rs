use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    CookOptions, CookProduct, EditorChange, InstalledTerrain, NativeWorld, PlacementMarker,
    PortalEndpoint, Pose, SpaceScene, TerrainBrush, TerrainEdit, TerrainEditBlockers,
    TerrainLayout, TerrainLod, TerrainOverrides, TerrainSampleChange, TextureLayout,
    USER_LAYER_FORMAT_VERSION, USER_LAYER_KEY, WORLD_FORMAT_VERSION, WORLD_INDEX_FORMAT_VERSION,
    WORLD_INDEX_KEY, WorldEditor, WorldError, WorldIndex, WorldProductBuild, WorldProductCache,
    WorldRepresentation,
};
use serde_json::{Value, json};

#[path = "../examples/support/portal_lab.rs"]
mod portal_lab_records;

fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab")
}

fn source(key: &str) -> io::Result<Vec<u8>> {
    fs::read(source_root().join(key))
}

fn catalog(
    index: &Arc<WorldIndex>,
) -> Result<Arc<mundus_world::records_native::NativeCatalog>, WorldError> {
    let assets = Vfs::new(vec![Mount::loose(&source_root()).unwrap()]);
    portal_lab_records::portal_lab_catalog(index, &assets)
}

fn native(index: WorldIndex) -> NativeWorld {
    let index = Arc::new(index);
    NativeWorld::new(index.clone(), catalog(&index).unwrap()).unwrap()
}

fn open_editor(read: impl FnMut(&str) -> io::Result<Vec<u8>>) -> Result<WorldEditor, WorldError> {
    WorldEditor::open_with_catalog(read, catalog)
}

fn open_editor_index(
    read: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> Result<WorldEditor, WorldError> {
    WorldEditor::open_index_with_catalog(read, catalog)
}

fn cook_to(
    read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    write: impl FnMut(&str, &[u8]) -> io::Result<()>,
    stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
) -> Result<(), WorldError> {
    CookOptions::default().cook_to_with_catalog(read, write, stage_payload, catalog)
}

fn cook_cached_to(
    read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    write: impl FnMut(&str, &[u8]) -> io::Result<()>,
    stage_payload: impl FnMut(&str, u64) -> io::Result<()>,
    cache: &mut dyn WorldProductCache,
) -> Result<(), WorldError> {
    CookOptions::default().cook_cached_to_with_catalog(read, write, stage_payload, cache, catalog)
}

fn cook(
    read: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> Result<BTreeMap<String, Vec<u8>>, WorldError> {
    let mut output = BTreeMap::new();
    let mut payloads = BTreeMap::new();
    let mut last_key = None;
    cook_to(
        read,
        |key, bytes| {
            assert!(output.insert(key.to_owned(), bytes.to_vec()).is_none());
            last_key = Some(key.to_owned());
            Ok(())
        },
        |key, len| stage_payload(&mut payloads, key, len),
    )?;
    assert_eq!(last_key.as_deref(), Some(WORLD_INDEX_KEY));
    output.extend(payloads);
    Ok(output)
}

fn stage_payload(output: &mut BTreeMap<String, Vec<u8>>, key: &str, len: u64) -> io::Result<()> {
    let bytes = source(key)?;
    assert_eq!(bytes.len() as u64, len);
    assert!(output.insert(key.to_owned(), bytes).is_none());
    Ok(())
}

fn authored_index() -> WorldIndex {
    WorldIndex::from_bytes(&source(WORLD_INDEX_KEY).unwrap()).unwrap()
}

#[test]
fn world_index_v10_requires_unambiguous_spatial_bindings() {
    let bytes = fs::read(source_root().join(WORLD_INDEX_KEY)).unwrap();
    let mut header: Value = serde_json::from_slice(&bytes).unwrap();
    let parse = |value: &Value| WorldIndex::from_bytes(&serde_json::to_vec(value).unwrap());
    let index = parse(&header).unwrap();
    assert_eq!(index.version, WORLD_INDEX_FORMAT_VERSION);
    let count = index.record_bases.len();
    assert!(count >= 3);
    assert!(index.record_bases.iter().any(|base| base.origin.is_some()));
    let bindings = header["record_bases"].as_array_mut().unwrap();
    let definition = bindings[0]["definition"].clone();
    bindings.push(json!({"id":"other-base","definition":definition}));
    assert_eq!(parse(&header).unwrap().record_bases.len(), count + 1);

    let mut duplicate = header.clone();
    duplicate["record_bases"][count]["id"] = duplicate["record_bases"][0]["id"].clone();
    let message = parse(&duplicate).unwrap_err().to_string();
    assert!(message.contains("duplicate base object ID"), "{message}");
    let mut inline = header.clone();
    inline["base_objects"] = json!([]);
    assert!(matches!(parse(&inline), Err(WorldError::Json { .. })));

    header["record_bases"][count]["definition"] = json!("mundus.base:0x0");
    assert!(matches!(parse(&header), Err(WorldError::Json { .. })));
    header.as_object_mut().unwrap().remove("record_bases");
    assert!(matches!(parse(&header), Err(WorldError::Json { .. })));
    header["version"] = json!(9);
    assert!(matches!(
        parse(&header),
        Err(WorldError::Version {
            found: 9,
            expected: WORLD_INDEX_FORMAT_VERSION,
            ..
        })
    ));
    let scene = SpaceScene::from_bytes(&source(&index.spaces[0].scene).unwrap()).unwrap();
    assert_eq!(scene.version, WORLD_FORMAT_VERSION);
}

fn assert_position(got: [f32; 3], want: [f32; 3]) {
    for (got, want) in got.into_iter().zip(want) {
        assert!((got - want).abs() < 1e-4, "{got} != {want}");
    }
}

fn assert_rotation(got: [f32; 4], want: [f32; 4]) {
    let dot: f32 = got.into_iter().zip(want).map(|(a, b)| a * b).sum();
    assert!((dot.abs() - 1.0).abs() < 1e-4, "{got:?} != {want:?}");
}

#[test]
fn scene_terrain_matches_the_index_representation() {
    let index = authored_index();
    let space = index.space("courtyard").unwrap();
    let authored = SpaceScene::from_bytes(&source(&space.scene).unwrap()).unwrap();
    let mut cooked_index = index.clone();
    cooked_index.representation = WorldRepresentation::Cooked;
    assert!(
        native(cooked_index.clone())
            .check_scene(space, &authored)
            .is_err()
    );

    let mut record = serde_json::to_value(&authored).unwrap();
    let terrain = &record["terrain"];
    record["terrain_pages"] = json!({
        "origin": terrain["origin"],
        "spacing": terrain["spacing"],
        "dimensions": terrain["dimensions"],
    });
    let mixed = serde_json::to_vec(&record).unwrap();
    assert!(SpaceScene::from_bytes(&mixed).is_err());
    record["terrain"] = Value::Null;
    let mixed_with_null = serde_json::to_vec(&record).unwrap();
    assert!(SpaceScene::from_bytes(&mixed_with_null).is_err());
    record.as_object_mut().unwrap().remove("terrain");
    let runtime = serde_json::to_vec(&record).unwrap();
    let decoded = SpaceScene::from_bytes(&runtime).unwrap();
    native(cooked_index.clone())
        .check_scene(space, &decoded)
        .unwrap();
    assert!(native(index.clone()).check_scene(space, &decoded).is_err());
    assert!(
        open_editor(|key| {
            if key == space.scene {
                return Ok(runtime.clone());
            }
            source(key)
        })
        .is_err()
    );
    assert!(
        cook(|key| {
            if key == space.scene {
                return Ok(runtime.clone());
            }
            source(key)
        })
        .is_err()
    );
}

#[test]
fn rejects_outdated_scene_and_user_layer_versions() {
    let scene_key = authored_index().spaces[0].scene.clone();
    let cooked = cook(source).unwrap();
    let with_previous_version = |bytes: &[u8]| {
        let mut record: Value = serde_json::from_slice(bytes).unwrap();
        record["version"] = json!(7);
        serde_json::to_vec(&record).unwrap()
    };
    for bytes in [&source(&scene_key).unwrap(), &cooked[&scene_key]] {
        assert!(matches!(
            SpaceScene::from_bytes(&with_previous_version(bytes)).unwrap_err(),
            WorldError::Version { found: 7, .. }
        ));
    }
    let layer =
        br#"{"version":8,"world":"portal-lab","portals":[],"placements":[],"terrain_samples":[],"suns":[]}"#;
    let error = open_editor(|key| match key {
        USER_LAYER_KEY => Ok(layer.to_vec()),
        WORLD_INDEX_KEY => source(key),
        _ => panic!("V8 user layer must be rejected before loading scenes"),
    })
    .err()
    .unwrap();
    assert!(matches!(
        error,
        WorldError::Resource { key, source }
            if key == USER_LAYER_KEY && matches!(*source, WorldError::Version { found: 8, expected: USER_LAYER_FORMAT_VERSION, .. })
    ));
}

#[test]
fn sun_overrides_reject_invalid_targets_and_only_replace_selected_fields() {
    let space = "courtyard";
    let scene_key = authored_index().space(space).unwrap().scene.clone();
    let mut raw_scene: Value = serde_json::from_slice(&source(&scene_key).unwrap()).unwrap();
    let original = SpaceScene::from_bytes(&source(&scene_key).unwrap())
        .unwrap()
        .sun
        .unwrap();
    raw_scene.as_object_mut().unwrap().remove("sun");
    let without_sun = serde_json::to_vec(&raw_scene).unwrap();
    let direction = [0.2, -0.9, -0.35];
    let read = |suns: Value, has_sun: bool| {
        let layer = serde_json::to_vec(&json!({
            "version": USER_LAYER_FORMAT_VERSION, "world": "portal-lab",
            "portals": [], "placements": [], "terrain_heights": [], "terrain_paint": [], "suns": suns
        }))
        .unwrap();
        open_editor(|key| {
            if key == USER_LAYER_KEY {
                Ok(layer.clone())
            } else if !has_sun && key == scene_key {
                Ok(without_sun.clone())
            } else {
                source(key)
            }
        })
    };
    let direction_only = json!([{"space": space, "direction": direction}]);
    let editor = read(direction_only.clone(), true).unwrap();
    let sun = editor.scene(space).unwrap().sun.unwrap();
    assert_eq!(sun.direction, direction);
    assert_eq!(sun.illuminance, original.illuminance);
    for (suns, has_sun) in [
        (direction_only, false),
        (json!([{"space": space}]), true),
        (json!([{"space": "missing", "direction": direction}]), true),
        (json!([{"space": space, "direction": [0., 0., 0.]}]), true),
        (json!([{"space": space, "illumination": 1.0}]), true),
        (json!([{"space": space, "illuminance": null}]), true),
        (
            json!([{"space": space, "direction": direction}, {"space": space, "illuminance": 100.0}]),
            true,
        ),
    ] {
        let error = read(suns, has_sun).err().expect("invalid sun override");
        assert!(matches!(error, WorldError::Resource { key, .. } if key == USER_LAYER_KEY));
    }
}

#[test]
fn cooks_a_minimal_index_with_separate_scene_payloads() {
    let cooked = cook(source).unwrap();
    let index = WorldIndex::from_bytes(&cooked[WORLD_INDEX_KEY]).unwrap();
    assert_eq!(
        authored_index().representation,
        WorldRepresentation::Authoring
    );
    assert_eq!(index.representation, WorldRepresentation::Cooked);
    assert_eq!(index.spaces.len(), 2);
    assert_eq!(index.portals.len(), 1);
    let mut expected_keys = index.spaces.len() + index.textures.len() + index.meshes.len() + 1;
    for texture in &index.textures {
        let layout = TextureLayout::new(texture.width, texture.height).unwrap();
        assert_eq!(cooked[&texture.key].len() as u64, layout.byte_len());
        assert_eq!(cooked[&texture.key], source(&texture.key).unwrap());
    }
    for mesh in &index.meshes {
        assert_eq!(cooked[&mesh.key].len() as u64, mesh.byte_len().unwrap());
        assert_eq!(cooked[&mesh.key], source(&mesh.key).unwrap());
    }
    for space in &index.spaces {
        let scene = SpaceScene::from_bytes(&cooked[&space.scene]).unwrap();
        native(index.clone()).check_scene(space, &scene).unwrap();
        assert!(scene.terrain.is_none());
        assert!(
            cooked.contains_key(&mundus_world::PlacementPages::index_key(
                &index.id, &space.id
            ))
        );
        let mut cell_counts = BTreeMap::<_, usize>::new();
        for row in &scene.placements {
            let cell = mundus_world::PlacementPageId::cell_for_pose(row.pose);
            *cell_counts.entry(cell).or_default() += 1;
        }
        expected_keys +=
            1 + usize::from(!scene.water_surfaces.is_empty() || !scene.grass_patches.is_empty());
        expected_keys += cell_counts
            .values()
            .map(|count| count.div_ceil(mundus_world::PlacementPageId::MAX_ROWS))
            .sum::<usize>();
        if let Some(layout) = scene.terrain_pages {
            for coord in layout.pages() {
                for lod in [TerrainLod::Coarse, TerrainLod::Fine] {
                    let key = TerrainLayout::key(&space.id, coord, lod);
                    layout.decode_page(coord, lod, &cooked[&key]).unwrap();
                    expected_keys += 1;
                }
            }
        }
        assert!(
            scene
                .placements
                .iter()
                .any(|placement| placement.id == "floor")
        );
    }
    assert_eq!(cooked.len(), expected_keys);
    let courtyard = SpaceScene::from_bytes(&cooked[&index.spaces[0].scene]).unwrap();
    let observatory = SpaceScene::from_bytes(&cooked[&index.spaces[1].scene]).unwrap();
    assert!(
        native(index.clone())
            .check_scene(&index.spaces[0], &courtyard)
            .is_ok()
    );
    assert!(
        native(index.clone())
            .check_scene(&index.spaces[1], &observatory)
            .is_ok()
    );
    let west = courtyard
        .placements
        .iter()
        .find(|p| p.id == "sculpture-west")
        .unwrap();
    let east = courtyard
        .placements
        .iter()
        .find(|p| p.id == "sculpture-east")
        .unwrap();
    let inside = observatory
        .placements
        .iter()
        .find(|p| p.id == "sculpture")
        .unwrap();
    assert_eq!(west.base, east.base);
    assert_eq!(west.base, inside.base);
    assert_ne!(west.pose, east.pose);
    assert_eq!(west.marker, Some(PlacementMarker::Inspectable));
    assert_eq!(east.marker, None);
    assert_eq!(cooked, cook(source).unwrap());
}

#[test]
fn scene_cache_only_rebuilds_for_affected_scene_inputs() {
    #[derive(Default)]
    struct Cache {
        entries: BTreeMap<[u8; 32], Vec<u8>>,
        scene_misses: usize,
    }

    impl WorldProductCache for Cache {
        fn product(
            &mut self,
            product: CookProduct,
            key: [u8; 32],
            compile: &mut WorldProductBuild<'_>,
        ) -> Result<Vec<u8>, WorldError> {
            if let Some(bytes) = self.entries.get(&key) {
                return Ok(bytes.clone());
            }
            let bytes = compile(self)?;
            self.scene_misses += usize::from(product == CookProduct::Scene);
            self.entries.insert(key, bytes.clone());
            Ok(bytes)
        }
    }

    let mut cache = Cache::default();
    let mut cook = |overrides: &BTreeMap<String, Vec<u8>>| {
        let mut output = BTreeMap::new();
        let mut payloads = BTreeMap::new();
        cache.scene_misses = 0;
        cook_cached_to(
            |key| overrides.get(key).cloned().map_or_else(|| source(key), Ok),
            |key, bytes| {
                output.insert(key.to_owned(), bytes.to_vec());
                Ok(())
            },
            |key, len| stage_payload(&mut payloads, key, len),
            &mut cache,
        )
        .unwrap();
        output.extend(payloads);
        (cache.scene_misses, output)
    };

    let index = authored_index();
    let courtyard = &index.spaces[0].scene;
    let observatory = &index.spaces[1].scene;
    let mut inputs = BTreeMap::new();
    let (misses, baseline) = cook(&inputs);
    assert_eq!(misses, 2);
    assert_eq!(baseline, crate::cook(source).unwrap());
    assert_eq!(cook(&inputs), (0, baseline.clone()));

    let mut endpoint = index.portals[0].b.clone();
    endpoint.pose.translation[0] += 0.0625;
    let mut layer = json!({
        "version": USER_LAYER_FORMAT_VERSION, "world": &index.id,
        "portals": [{ "id": &index.portals[0].id, "b": endpoint, "half_size": [1.1, 1.6] }],
        "placements": [], "terrain_heights": [], "terrain_paint": [], "suns": []
    });
    inputs.insert(
        USER_LAYER_KEY.to_owned(),
        serde_json::to_vec(&layer).unwrap(),
    );
    let (misses, portal_only) = cook(&inputs);
    assert_eq!(misses, 0);
    let cooked_index = WorldIndex::from_bytes(&portal_only[WORLD_INDEX_KEY]).unwrap();
    assert_eq!(cooked_index.portals[0].b, endpoint);
    assert_eq!(cooked_index.portals[0].a, index.portals[0].a);
    assert_eq!(cooked_index.portals[0].half_size, [1.1, 1.6]);
    for (key, original) in &baseline {
        if key != WORLD_INDEX_KEY {
            assert_eq!(&portal_only[key], original, "{key}");
        }
    }

    layer["terrain_heights"] = json!([{
        "space": "courtyard", "coordinate": [3, 2], "height": 1.0
    }]);
    layer["terrain_paint"] = json!([{
        "space": "courtyard", "coordinate": [3, 2], "material": 7
    }]);
    inputs.insert(
        USER_LAYER_KEY.to_owned(),
        serde_json::to_vec(&layer).unwrap(),
    );
    let (misses, terrain_only) = cook(&inputs);
    assert_eq!(misses, 0);
    assert_eq!(terrain_only[courtyard], baseline[courtyard]);
    let fine = TerrainLayout::key("courtyard", [0, 0], TerrainLod::Fine);
    assert_ne!(terrain_only[&fine], baseline[&fine]);
    assert_eq!(terrain_only[observatory], baseline[observatory]);

    let mut edited_index = index.clone();
    edited_index.spaces[1].bounds.max[0] += 1.0;
    inputs.insert(
        WORLD_INDEX_KEY.to_owned(),
        serde_json::to_vec(&edited_index).unwrap(),
    );
    let (misses, changed_bounds) = cook(&inputs);
    assert_eq!(misses, 1);
    assert_ne!(
        changed_bounds[WORLD_INDEX_KEY],
        terrain_only[WORLD_INDEX_KEY]
    );

    let mut whitespace_edit = source(observatory).unwrap();
    whitespace_edit.push(b'\n');
    inputs.insert(observatory.clone(), whitespace_edit);
    let (misses, changed_bytes) = cook(&inputs);
    assert_eq!(misses, 0);
    assert_eq!(changed_bytes, changed_bounds);
}

#[test]
fn authoring_rejects_a_cooked_baseline_before_reading_the_user_layer() {
    let mut editor = open_editor(source).unwrap();
    let portal_id = editor.index().portals[0].id.clone();
    assert!(editor.set_portal_half_size(&portal_id, [1.1, 1.6]).unwrap());
    let mut saved = Vec::new();
    editor.write_user_layer(&mut saved).unwrap();
    let authoring = |key: &str| {
        if key == USER_LAYER_KEY {
            return Ok(saved.clone());
        }
        source(key)
    };
    let published = cook(authoring).unwrap();
    let cooked = |key: &str| {
        assert_ne!(key, USER_LAYER_KEY);
        published
            .get(key)
            .cloned()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    };
    assert!(
        open_editor(cooked)
            .err()
            .unwrap()
            .to_string()
            .contains("cooked")
    );
    assert!(cook(cooked).unwrap_err().to_string().contains("cooked"));

    let original = open_editor(authoring).unwrap();
    assert_eq!(original.index().portals[0].half_size, [1.1, 1.6]);
    let mut recovered = Vec::new();
    original.write_user_layer(&mut recovered).unwrap();
    assert_eq!(recovered, saved);
}

#[test]
fn traversal_rotates_pose_and_keeps_motion_beyond_the_plane() {
    let index = authored_index();
    let portal = &index.portals[0];
    let start = Pose {
        translation: [0.8, 1.9, 1.0],
        rotation: [0.0, 0.25881904, 0.0, 0.9659258],
    };
    let end = Pose {
        translation: [0.2, 1.6, -0.5],
        ..start
    };
    let crossing = portal
        .crossing("courtyard", start.translation, end)
        .unwrap();
    assert_eq!(crossing.destination_space, "observatory");
    assert_position(crossing.intersection, [0.4, 1.7, 0.0]);
    assert_position(crossing.pose.translation, [-5.5, 1.6, 0.2]);
    assert_rotation(crossing.pose.rotation, [0.0, -0.5, 0.0, 0.8660254]);

    let mapped_start = portal.map_pose("courtyard", start).unwrap();
    let reverse = portal
        .crossing("observatory", crossing.pose.translation, mapped_start)
        .unwrap();
    assert_eq!(reverse.destination_space, "courtyard");
    assert_position(reverse.pose.translation, start.translation);
    assert_rotation(reverse.pose.rotation, start.rotation);
}

#[test]
fn rejects_frame_misses_and_movement_from_the_back() {
    let index = authored_index();
    let portal = &index.portals[0];
    let outside = Pose {
        translation: [1.3, 1.7, -0.5],
        rotation: [0.0, 0.0, 0.0, 1.0],
    };
    assert!(
        portal
            .crossing("courtyard", [1.3, 1.7, 0.5], outside)
            .is_none()
    );
    let front = Pose {
        translation: [0.0, 1.7, 0.5],
        ..outside
    };
    assert!(
        portal
            .crossing("courtyard", [0.0, 1.7, -0.5], front)
            .is_none()
    );
    assert!(
        portal
            .crossing("missing", [0.0, 1.7, 0.5], outside)
            .is_none()
    );
}

#[test]
fn rejects_bad_versions_paths_spaces_and_placement_identities() {
    assert!(matches!(
        WorldIndex::from_bytes(br#"{"version": 12, "legacy": []}"#).unwrap_err(),
        WorldError::Version { found: 12, .. }
    ));
    let base: Value = serde_json::from_slice(&source(WORLD_INDEX_KEY).unwrap()).unwrap();
    let mut missing_representation = base.clone();
    missing_representation
        .as_object_mut()
        .unwrap()
        .remove("representation");
    assert!(WorldIndex::from_bytes(&serde_json::to_vec(&missing_representation).unwrap()).is_err());
    for (path, value) in [
        ("/version", json!(0)),
        ("/representation", json!("unknown")),
        ("/spaces/0/scene", json!("../courtyard.json")),
        ("/portals/0/b/space", json!("missing")),
        ("/portals/0/frame_half_size", json!([0.0, 1.65])),
        ("/portals/0/frame_half_size", json!([2.0, 7.0])),
        ("/portals/0/half_size", json!([30.0, 1.65])),
        ("/spawn/pose/rotation", json!([0.0, 0.0, 0.0, 2.0])),
    ] {
        let mut invalid = base.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        let error = WorldIndex::from_bytes(&serde_json::to_vec(&invalid).unwrap()).unwrap_err();
        if path == "/version" {
            assert!(matches!(error, WorldError::Version { found: 0, .. }));
        }
    }
    let index = authored_index();
    let key = &index.spaces[0].scene;
    let mut invalid: Value = serde_json::from_slice(&source(key).unwrap()).unwrap();
    let placements = invalid["placements"].as_array_mut().unwrap();
    placements.push(placements[0].clone());
    assert!(SpaceScene::from_bytes(&serde_json::to_vec(&invalid).unwrap()).is_err());

    let error = cook(|key| {
        if key == index.spaces[0].scene {
            return source(&index.spaces[1].scene);
        }
        source(key)
    });
    assert!(error.is_err());
}

#[test]
fn rejects_duplicate_geometry_and_dangling_references() {
    let original: Value = serde_json::from_slice(&source(WORLD_INDEX_KEY).unwrap()).unwrap();
    for (path, value, message) in [
        (
            "/record_bases/1/id",
            original["record_bases"][0]["id"].clone(),
            "duplicate base object ID",
        ),
        (
            "/meshes/1/id",
            original["meshes"][0]["id"].clone(),
            "duplicate mesh ID",
        ),
        (
            "/meshes/1/key",
            original["meshes"][0]["key"].clone(),
            "duplicate mesh ID",
        ),
        (
            "/meshes/0/key",
            json!("world/portal-lab/spaces/courtyard.json/child.mesh"),
            "both a file and a directory",
        ),
    ] {
        let mut invalid = original.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        let error = WorldIndex::from_bytes(&serde_json::to_vec(&invalid).unwrap()).unwrap_err();
        assert!(error.to_string().contains(message), "{path}: {error}");
    }
    let index = authored_index();
    let mut scene = SpaceScene::from_bytes(&source(&index.spaces[0].scene).unwrap()).unwrap();
    scene.placements[0].base = "missing".into();
    let error = native(index.clone())
        .check_scene(&index.spaces[0], &scene)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("placement courtyard/floor references unknown base object"),
        "{error}"
    );
}

#[test]
fn editor_and_sparse_layer_use_rotated_noncentered_planar_mesh_bounds() {
    let mut index = authored_index();
    let mesh = index
        .meshes
        .iter_mut()
        .find(|mesh| mesh.id == "obelisk")
        .unwrap();
    mesh.bounds.min = [0.25, 0.0, -1.5];
    mesh.bounds.max = [2.0, 0.0, 0.2];
    let index_bytes = serde_json::to_vec(&index).unwrap();
    let read = |key: &str| {
        if key == WORLD_INDEX_KEY {
            return Ok(index_bytes.clone());
        }
        source(key)
    };
    let rotated = Pose {
        translation: [9.8, 0.65, 8.2],
        rotation: [
            0.0,
            std::f32::consts::FRAC_1_SQRT_2,
            0.0,
            std::f32::consts::FRAC_1_SQRT_2,
        ],
    };
    let unrotated = Pose {
        rotation: Pose::IDENTITY.rotation,
        ..rotated
    };
    let mut editor = open_editor(read).unwrap();
    let error = editor
        .set_placement_pose("courtyard", "obelisk", unrotated)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("courtyard/obelisk extends outside its space")
    );
    assert!(
        editor
            .set_placement_pose("courtyard", "obelisk", rotated)
            .unwrap()
    );
    let mut layer = Vec::new();
    editor.write_user_layer(&mut layer).unwrap();
    let reopened = open_editor(|key| {
        if key == USER_LAYER_KEY {
            return Ok(layer.clone());
        }
        read(key)
    })
    .unwrap();
    assert_eq!(reopened.scene("courtyard"), editor.scene("courtyard"));

    let mut invalid: Value = serde_json::from_slice(&layer).unwrap();
    invalid["placements"][0]["pose"] = json!(unrotated);
    let error = open_editor(|key| {
        if key == USER_LAYER_KEY {
            return Ok(serde_json::to_vec(&invalid).unwrap());
        }
        read(key)
    })
    .err()
    .unwrap();
    assert!(matches!(error, WorldError::Resource { key, source }
        if key == USER_LAYER_KEY && source.to_string().contains("courtyard/obelisk extends outside its space")));
}

#[test]
fn brush_changes_report_pages_at_the_seam_and_height_halo() {
    let space = "courtyard";
    let mut editor = open_editor(source).unwrap();
    let paint = TerrainEdit::Paint { material: 42 };
    let raise = TerrainEdit::Height { delta: 0.5 };
    for (coordinate, edit, pages) in [
        ([24, 15], paint, &[[1, 0]][..]),
        ([24, 16], paint, &[[1, 0], [1, 1]][..]),
        ([24, 17], paint, &[[1, 1]][..]),
        ([24, 14], raise, &[[1, 0]][..]),
        ([24, 15], raise, &[[1, 0], [1, 1]][..]),
        ([24, 16], raise, &[[1, 0], [1, 1]][..]),
        ([24, 17], raise, &[[1, 0], [1, 1]][..]),
        ([24, 18], raise, &[[1, 1]][..]),
        ([15, 15], raise, &[[0, 0], [0, 1], [1, 0]][..]),
        ([16, 16], paint, &[[0, 0], [0, 1], [1, 0], [1, 1]][..]),
        ([48, 32], raise, &[[2, 1]][..]),
    ] {
        let terrain = editor.scene(space).unwrap().terrain.as_ref().unwrap();
        let before_sample = terrain.sample(coordinate).unwrap();
        let layout = TerrainLayout::from(terrain);
        let [x, _, z] = terrain.sample_position(coordinate).unwrap();
        let brush = TerrainBrush {
            center: [x, z],
            radius: terrain.spacing * 0.5,
            edit,
        };
        let page_hashes = |editor: &WorldEditor| {
            let terrain = editor.scene(space).unwrap().terrain.as_ref().unwrap();
            layout
                .pages()
                .map(|coord| {
                    layout
                        .source_hash(terrain, coord, TerrainLod::Fine)
                        .unwrap()
                })
                .collect::<Vec<_>>()
        };
        let before = page_hashes(&editor);
        let expect = |before, after| {
            Some(EditorChange::Terrain {
                space: space.to_owned(),
                pages: BTreeSet::from_iter(pages.iter().copied()),
                samples: vec![TerrainSampleChange {
                    coordinate,
                    before,
                    after,
                }],
            })
        };
        assert!(editor.apply_terrain_brush(space, brush).unwrap());
        let after_sample = editor
            .scene(space)
            .unwrap()
            .terrain
            .as_ref()
            .unwrap()
            .sample(coordinate)
            .unwrap();
        assert_eq!(
            editor.take_last_change(),
            expect(before_sample, after_sample),
            "{coordinate:?} {edit:?}"
        );
        assert_eq!(editor.take_last_change(), None);
        let after = page_hashes(&editor);
        let changed: BTreeSet<_> = layout
            .pages()
            .zip(before.iter().zip(&after))
            .filter_map(|(coord, (a, b))| (a != b).then_some(coord))
            .collect();
        assert_eq!(changed, BTreeSet::from_iter(pages.iter().copied()));
        assert!(editor.undo());
        assert_eq!(
            editor.take_last_change(),
            expect(after_sample, before_sample)
        );
        assert_eq!(page_hashes(&editor), before);
        assert!(editor.redo());
        assert_eq!(
            editor.take_last_change(),
            expect(before_sample, after_sample)
        );
        assert_eq!(page_hashes(&editor), after);
        assert!(editor.undo());
        assert_eq!(
            editor.take_last_change(),
            expect(after_sample, before_sample)
        );
    }
}

#[test]
fn sparse_layer_round_trips_an_effective_signed_zero_height() {
    let space = "courtyard";
    let scene_key = authored_index().space(space).unwrap().scene.clone();
    let mut scene = SpaceScene::from_bytes(&source(&scene_key).unwrap()).unwrap();
    let terrain = scene.terrain.as_mut().unwrap();
    let coordinate = [24, 15];
    let idx = (coordinate[1] * terrain.dimensions[0] + coordinate[0]) as usize;
    terrain.samples[idx].height = -0.0;
    let base = terrain.samples[idx];
    let [x, _, z] = terrain.sample_position(coordinate).unwrap();
    let radius = terrain.spacing * 0.25;
    let bytes = serde_json::to_vec(&scene).unwrap();
    let read = |key: &str| {
        if key == scene_key {
            Ok(bytes.clone())
        } else {
            source(key)
        }
    };
    let mut editor = open_editor(read).unwrap();
    let sample = |world: &WorldEditor| {
        world
            .scene(space)
            .unwrap()
            .terrain
            .as_ref()
            .unwrap()
            .sample(coordinate)
            .unwrap()
    };
    for (delta, changed, expected) in [(0.0, false, -0.0f32), (1.0, true, 1.0), (-1.0, true, 0.0)] {
        let brush = TerrainBrush {
            center: [x, z],
            radius,
            edit: TerrainEdit::Height { delta },
        };
        assert_eq!(editor.apply_terrain_brush(space, brush).unwrap(), changed);
        assert_eq!(sample(&editor).height.to_bits(), expected.to_bits());
    }
    let mut saved = Vec::new();
    editor.write_user_layer(&mut saved).unwrap();
    let layer: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(
        layer["terrain_heights"],
        json!([{
            "space":space, "coordinate":coordinate, "height":0.0
        }])
    );
    assert_eq!(layer["terrain_paint"], json!([]));
    let reopened = open_editor(|key| {
        if key == USER_LAYER_KEY {
            Ok(saved.clone())
        } else {
            read(key)
        }
    })
    .unwrap();
    assert_eq!(sample(&reopened).height.to_bits(), 0.0f32.to_bits());
    assert_eq!(sample(&reopened).material, base.material);
    let mut resaved = Vec::new();
    reopened.write_user_layer(&mut resaved).unwrap();
    assert_eq!(saved, resaved);
}

#[test]
fn seam_edits_are_shared_undoable_and_reopened_from_a_loose_layer() {
    let mut editor = open_editor(source).unwrap();
    assert_eq!(editor.take_last_change(), None);
    let sample = |editor: &WorldEditor, coordinate| {
        editor
            .scene("courtyard")
            .unwrap()
            .terrain
            .as_ref()
            .unwrap()
            .sample(coordinate)
            .unwrap()
    };
    let seam = [24, 16];
    let north_cell = [24, 15];
    let south_cell = [24, 16];
    let before = sample(&editor, seam);
    let check_seam_change = |editor: &mut WorldEditor, before, after| {
        let Some(EditorChange::Terrain { space, samples, .. }) = editor.take_last_change() else {
            panic!("expected a terrain edit");
        };
        assert_eq!(space, "courtyard");
        let mut changes = samples.iter().filter(|change| change.coordinate == seam);
        assert_eq!(
            changes.next(),
            Some(&TerrainSampleChange {
                coordinate: seam,
                before,
                after
            })
        );
        assert!(changes.next().is_none());
        assert!(samples.iter().all(|change| change.before != change.after));
    };
    let raise = TerrainBrush {
        center: [6.0, 5.0],
        radius: 1.5,
        edit: TerrainEdit::Height { delta: 1.0 },
    };
    let north_before = sample(&editor, [24, 15]).height;
    let south_before = sample(&editor, [24, 17]).height;
    assert!(editor.apply_terrain_brush("courtyard", raise).unwrap());
    let raised_sample = sample(&editor, seam);
    check_seam_change(&mut editor, before, raised_sample);
    let raised = raised_sample.height;
    assert!((raised - (before.height + 1.0)).abs() < 1e-4);
    assert!(sample(&editor, [24, 15]).height > north_before);
    assert!(sample(&editor, [24, 17]).height > south_before);
    assert!(
        editor
            .apply_terrain_brush(
                "courtyard",
                TerrainBrush {
                    edit: TerrainEdit::Smooth { strength: 1.0 },
                    ..raise
                }
            )
            .unwrap()
    );
    let smoothed_sample = sample(&editor, seam);
    check_seam_change(&mut editor, raised_sample, smoothed_sample);
    let smoothed = smoothed_sample.height;
    assert!(smoothed < raised);
    let paint = TerrainBrush {
        edit: TerrainEdit::Paint { material: 7 },
        ..raise
    };
    assert!(editor.apply_terrain_brush("courtyard", paint).unwrap());
    let painted_sample = sample(&editor, seam);
    check_seam_change(&mut editor, smoothed_sample, painted_sample);
    assert!(!editor.apply_terrain_brush("courtyard", paint).unwrap());
    assert_eq!(editor.take_last_change(), None);
    assert_eq!(sample(&editor, seam).material, 7);
    assert_eq!(sample(&editor, [24, 15]).material, 7);
    assert_eq!(sample(&editor, [24, 17]).material, 7);
    let terrain = editor.scene("courtyard").unwrap().terrain.as_ref().unwrap();
    let south_of_north = terrain
        .sample_position([north_cell[0], north_cell[1] + 1])
        .unwrap();
    let north_of_south = terrain.sample_position(south_cell).unwrap();
    assert_eq!(south_of_north, north_of_south);
    assert_eq!(south_of_north, [6.0, smoothed, 5.0]);
    assert!(editor.undo());
    check_seam_change(&mut editor, painted_sample, smoothed_sample);
    assert_eq!(sample(&editor, seam).material, before.material);
    assert!(editor.undo());
    check_seam_change(&mut editor, smoothed_sample, raised_sample);
    assert_eq!(sample(&editor, seam).height, raised);
    assert!(editor.undo());
    check_seam_change(&mut editor, raised_sample, before);
    assert_eq!(sample(&editor, seam), before);
    assert!(editor.redo());
    check_seam_change(&mut editor, before, raised_sample);
    assert!(editor.redo());
    check_seam_change(&mut editor, raised_sample, smoothed_sample);
    assert!(editor.redo());
    check_seam_change(&mut editor, smoothed_sample, painted_sample);
    assert_eq!(sample(&editor, seam).height, smoothed);
    assert_eq!(sample(&editor, seam).material, 7);

    let portal_id = editor.index().portals[0].id.clone();
    assert!(editor.set_portal_half_size(&portal_id, [1.1, 1.6]).unwrap());
    assert_eq!(editor.take_last_change(), Some(EditorChange::Portal));
    let pose = Pose {
        translation: [0.0, -0.3, 6.0],
        rotation: [0.0, 0.0, 0.0, 1.0],
    };
    assert!(
        editor
            .set_placement_pose("courtyard", "floor", pose)
            .unwrap()
    );
    assert!(
        !editor
            .set_placement_pose("courtyard", "floor", pose)
            .unwrap()
    );
    assert!(editor.set_portal_half_size("unknown", [1.0, 1.0]).is_err());
    let placement_change = Some(EditorChange::Placement {
        space: "courtyard".to_owned(),
        ordinal: editor
            .scene("courtyard")
            .unwrap()
            .placements
            .iter()
            .position(|placement| placement.id == "floor")
            .unwrap(),
    });
    assert_eq!(editor.take_last_change(), placement_change);
    assert_eq!(editor.take_last_change(), None);
    assert!(editor.undo());
    assert_eq!(editor.take_last_change(), placement_change);
    assert!(editor.undo());
    assert_eq!(editor.take_last_change(), Some(EditorChange::Portal));
    assert!(editor.redo());
    assert!(editor.redo());
    assert_eq!(editor.take_last_change(), placement_change);
    let layer = tempfile::tempdir().unwrap();
    let layer_path = layer.path().join(USER_LAYER_KEY);
    fs::create_dir_all(layer_path.parent().unwrap()).unwrap();
    editor
        .write_user_layer(File::create(layer_path).unwrap())
        .unwrap();
    let read = |key: &str| match fs::read(layer.path().join(key)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => source(key),
        result => result,
    };
    let mut reloaded = open_editor(read).unwrap();
    assert_eq!(reloaded.take_last_change(), None);
    assert!(!reloaded.undo());
    assert!(!reloaded.redo());
    assert_eq!(reloaded.take_last_change(), None);
    let cooked = cook(read).unwrap();
    let index = WorldIndex::from_bytes(&cooked[WORLD_INDEX_KEY]).unwrap();
    let scene = SpaceScene::from_bytes(&cooked[&index.spaces[0].scene]).unwrap();
    let mut expected = reloaded.index().header().as_ref().clone();
    expected.representation = WorldRepresentation::Cooked;
    assert_eq!(expected, index);
    let mut expected_scene = reloaded.scene("courtyard").unwrap().clone();
    expected_scene.terrain_pages = expected_scene
        .terrain
        .take()
        .as_ref()
        .map(TerrainLayout::from);
    assert_eq!(expected_scene, scene);
    assert_eq!(index.portals[0].half_size, [1.1, 1.6]);
    assert_eq!(sample(&reloaded, seam), sample(&editor, seam));
    let terrain = reloaded
        .scene("courtyard")
        .unwrap()
        .terrain
        .as_ref()
        .unwrap();
    let layout = TerrainLayout::from(terrain);
    for coord in layout.pages() {
        let snapshot = layout.snapshot_page(terrain, coord).unwrap();
        for lod in [TerrainLod::Coarse, TerrainLod::Fine] {
            let key = TerrainLayout::key("courtyard", coord, lod);
            assert_eq!(snapshot.build(lod).unwrap().encode(), cooked[&key]);
        }
    }
    assert_eq!(
        scene
            .placements
            .iter()
            .find(|p| p.id == "floor")
            .unwrap()
            .pose,
        pose
    );
    assert_ne!(
        reloaded
            .scene("observatory")
            .unwrap()
            .placements
            .iter()
            .find(|p| p.id == "floor")
            .unwrap()
            .pose,
        pose
    );
    let mut resaved = Vec::new();
    reloaded.write_user_layer(&mut resaved).unwrap();
    assert_eq!(resaved, read(USER_LAYER_KEY).unwrap());
    assert!(!cooked.contains_key(USER_LAYER_KEY));
}

#[test]
fn rejects_bad_user_layers_instead_of_cooking_the_base() {
    let index = authored_index();
    for (space, coordinate) in [("missing", [3, 2]), ("courtyard", [70, 2])] {
        let invalid = json!({
            "version": USER_LAYER_FORMAT_VERSION, "world": &index.id,
            "portals": [], "placements": [], "suns": [],
            "terrain_heights": [{ "space": space, "coordinate": coordinate, "height": 1.0 }],
            "terrain_paint": []
        });
        assert!(
            cook(|key| {
                if key == USER_LAYER_KEY {
                    return Ok(serde_json::to_vec(&invalid).unwrap());
                }
                source(key)
            })
            .is_err()
        );
    }
    assert!(
        cook(|key| {
            if key == USER_LAYER_KEY {
                return Err(io::Error::other("layer read failure"));
            }
            source(key)
        })
        .is_err()
    );
}

#[test]
fn a_failed_write_never_emits_the_new_index() {
    let mut attempted = Vec::new();
    let error = cook_to(
        source,
        |key, _| {
            attempted.push(key.to_owned());
            if attempted.len() == 2 {
                return Err(io::Error::other("staging failed"));
            }
            Ok(())
        },
        |_, _| panic!("staging stopped at the failed write"),
    )
    .unwrap_err();
    assert_eq!(attempted.len(), 2);
    assert!(matches!(error, WorldError::Io { key, .. } if key == attempted[1]));
    assert!(attempted.iter().all(|key| key != WORLD_INDEX_KEY));
}

#[test]
fn scene_decode_errors_identify_the_payload_key() {
    let index = authored_index();
    let broken_key = &index.spaces[1].scene;
    let error = cook(|key| {
        if key == broken_key {
            return Ok(b"malformed".to_vec());
        }
        source(key)
    })
    .unwrap_err();
    assert!(error.to_string().contains(broken_key));
}

#[test]
fn logical_payload_keys_cannot_be_both_files_and_directories() {
    let base: Value = serde_json::from_slice(&source(WORLD_INDEX_KEY).unwrap()).unwrap();
    for (first, second) in [
        (
            "scenes/part.json".to_owned(),
            "scenes/part.json/leaf.json".to_owned(),
        ),
        (
            format!("{WORLD_INDEX_KEY}/world.json"),
            "scenes/other.json".to_owned(),
        ),
        (
            format!("{USER_LAYER_KEY}/world.json"),
            "scenes/other.json".to_owned(),
        ),
        (
            "terrain/courtyard/0-0-fine.terrain/scene.json".to_owned(),
            "scenes/other.json".to_owned(),
        ),
    ] {
        let mut invalid = base.clone();
        invalid["spaces"][0]["scene"] = json!(first);
        invalid["spaces"][1]["scene"] = json!(second);
        assert!(WorldIndex::from_bytes(&serde_json::to_vec(&invalid).unwrap()).is_err());
    }
}

#[test]
fn invalid_brush_is_atomic_and_an_undone_delta_saves_empty() {
    let mut editor = open_editor(source).unwrap();
    let original = editor.scene("courtyard").unwrap().clone();
    let brush = TerrainBrush {
        center: [6.0, 5.0],
        radius: 1.5,
        edit: TerrainEdit::Height { delta: 100.0 },
    };
    assert!(editor.apply_terrain_brush("courtyard", brush).is_err());
    assert_eq!(editor.scene("courtyard"), Some(&original));
    assert!(!editor.undo());
    assert!(
        editor
            .apply_terrain_brush(
                "courtyard",
                TerrainBrush {
                    edit: TerrainEdit::Height { delta: 1.0 },
                    ..brush
                }
            )
            .unwrap()
    );
    assert!(editor.undo());
    let mut layer = Vec::new();
    editor.write_user_layer(&mut layer).unwrap();
    let layer: Value = serde_json::from_slice(&layer).unwrap();
    assert_eq!(layer["terrain_heights"], json!([]));
    assert_eq!(layer["terrain_paint"], json!([]));
    assert_eq!(editor.scene("courtyard"), Some(&original));
}

#[test]
fn paint_only_layer_inherits_a_changed_height_after_reopen() {
    let space = "courtyard";
    let scene_key = authored_index().space(space).unwrap().scene.clone();
    let coordinate = [24, 16];
    let mut scene = SpaceScene::from_bytes(&source(&scene_key).unwrap()).unwrap();
    let terrain = scene.terrain.as_mut().unwrap();
    let sample = (coordinate[1] * terrain.dimensions[0] + coordinate[0]) as usize;
    let [x, _, z] = terrain.sample_position(coordinate).unwrap();
    let brush = TerrainBrush {
        center: [x, z],
        radius: terrain.spacing * 0.25,
        edit: TerrainEdit::Paint { material: 7 },
    };
    let mut editor = open_editor(source).unwrap();
    assert!(editor.apply_terrain_brush(space, brush).unwrap());
    let mut written = Vec::new();
    editor.write_user_layer(&mut written).unwrap();
    let layer: Value = serde_json::from_slice(&written).unwrap();
    assert_eq!(layer["terrain_heights"], json!([]));
    assert_eq!(
        layer["terrain_paint"],
        json!([{ "space": space, "coordinate": coordinate, "material": 7 }])
    );

    terrain.samples[sample].height += 0.25;
    let expected = terrain.samples[sample];
    let changed = serde_json::to_vec(&scene).unwrap();
    let reopened = open_editor(|key| {
        if key == USER_LAYER_KEY {
            Ok(written.clone())
        } else if key == scene_key {
            Ok(changed.clone())
        } else {
            source(key)
        }
    })
    .unwrap();
    let actual = reopened.terrain(space).unwrap().sample(coordinate).unwrap();
    assert_eq!(actual.height, expected.height);
    assert_eq!(actual.material, 7);
}

#[test]
fn installed_terrain_undo_restores_owned_channel_presence() {
    let space = "courtyard";
    let base = open_editor(source).unwrap();
    let mut terrain = base.terrain(space).unwrap().clone();
    let coord = [24, 16];
    let index = (coord[1] * terrain.dimensions[0] + coord[0]) as usize;
    terrain.samples[index].material = 6;
    let accepted = terrain.samples[index];
    let [x, _, z] = terrain.sample_position(coord).unwrap();
    let brush = TerrainBrush {
        center: [x, z],
        radius: terrain.spacing * 0.25,
        edit: TerrainEdit::Height { delta: 0.25 },
    };
    let key = "test.terrain:0x1".parse().unwrap();
    let mut editor = WorldEditor::open_installed_terrain(
        Arc::clone(base.index()),
        [InstalledTerrain {
            space: space.into(),
            key,
            terrain,
            palette: [6, 7].into(),
            local: TerrainOverrides {
                paint: [(coord, 6)].into(),
                ..Default::default()
            },
            blocked: Default::default(),
        }],
    )
    .unwrap();
    let owned = |editor: &WorldEditor| editor.terrain_override(space).unwrap().1;
    assert!(owned(&editor).heights.is_empty());
    assert_eq!(owned(&editor).paint[&coord], 6);
    assert!(editor.apply_terrain_brush(space, brush).unwrap());
    assert!(
        editor
            .apply_terrain_brush(
                space,
                TerrainBrush {
                    edit: TerrainEdit::Paint { material: 7 },
                    ..brush
                }
            )
            .unwrap()
    );
    assert_eq!(owned(&editor).heights[&coord], accepted.height + 0.25);
    assert_eq!(owned(&editor).paint[&coord], 7);
    assert!(editor.undo());
    assert_eq!(owned(&editor).paint[&coord], 6);
    assert!(editor.undo());
    assert!(owned(&editor).heights.is_empty());
    assert_eq!(editor.terrain(space).unwrap().sample(coord), Some(accepted));
    assert!(editor.redo());
    assert_eq!(owned(&editor).heights[&coord], accepted.height + 0.25);
    assert!(editor.redo());
    assert_eq!(owned(&editor).paint[&coord], 7);
    assert!(editor.write_user_layer(io::sink()).is_err());
}

#[test]
fn installed_terrain_later_provider_blocks_only_the_written_channel_and_address() {
    let space = "courtyard";
    let base = open_editor(source).unwrap();
    let terrain = base.terrain(space).unwrap().clone();
    let coordinate = [24, 16];
    let adjacent = [25, 16];
    let accepted = terrain.sample(coordinate).unwrap();
    let masked_height = accepted.height + 0.125;
    let [x, _, z] = terrain.sample_position(coordinate).unwrap();
    let radius = terrain.spacing * 0.25;
    let wide_radius = terrain.spacing * 1.1;
    let initial = TerrainOverrides {
        heights: [(coordinate, masked_height)].into(),
        ..Default::default()
    };
    let mut editor = WorldEditor::open_installed_terrain(
        Arc::clone(base.index()),
        [InstalledTerrain {
            space: space.into(),
            key: "test.terrain:0x1".parse().unwrap(),
            terrain,
            palette: [accepted.material, 7].into(),
            local: initial.clone(),
            blocked: TerrainEditBlockers {
                heights: [coordinate].into(),
                paint: [adjacent].into(),
            },
        }],
    )
    .unwrap();
    let owned = |editor: &WorldEditor| editor.terrain_override(space).unwrap().1;
    let brush = TerrainBrush {
        center: [x, z],
        radius,
        edit: TerrainEdit::Height { delta: 0.25 },
    };
    assert!(editor.apply_terrain_brush(space, brush).is_err());
    assert!(!editor.undo());
    assert_eq!(owned(&editor), initial);
    let paint = TerrainBrush {
        edit: TerrainEdit::Paint { material: 7 },
        ..brush
    };
    assert!(
        editor
            .apply_terrain_brush(
                space,
                TerrainBrush {
                    radius: wide_radius,
                    ..paint
                }
            )
            .is_err()
    );
    assert!(!editor.undo());
    assert_eq!(owned(&editor), initial);
    assert!(editor.apply_terrain_brush(space, paint).unwrap());
    assert_eq!(owned(&editor).heights, initial.heights);
    assert_eq!(owned(&editor).paint[&coordinate], 7);
    assert_eq!(
        editor
            .terrain(space)
            .unwrap()
            .sample(coordinate)
            .unwrap()
            .height,
        accepted.height
    );
    assert!(editor.undo());
    assert_eq!(owned(&editor), initial);
    assert_eq!(
        editor.terrain(space).unwrap().sample(coordinate),
        Some(accepted)
    );
}

#[test]
fn portal_edits_cannot_open_through_the_structural_frame() {
    let mut editor = open_editor(source).unwrap();
    let portal_id = editor.index().portals[0].id.clone();
    let original = editor.index().portals[0].half_size;
    assert!(
        editor
            .set_portal_half_size(&portal_id, [1.3, 1.65])
            .is_err()
    );
    assert_eq!(editor.index().portals[0].half_size, original);
    assert!(!editor.undo());
    assert!(editor.set_portal_half_size(&portal_id, [1.1, 1.6]).unwrap());
    let portal = &editor.index().portals[0];
    let end = Pose {
        translation: [1.2, 1.7, -0.2],
        ..Pose::IDENTITY
    };
    let previous = [1.2, 1.7, 0.2];
    assert!(portal.crossing("courtyard", previous, end).is_none());
    assert_position(
        portal
            .frame_crossing("courtyard", previous, end)
            .unwrap()
            .intersection,
        [1.2, 1.7, 0.0],
    );
    assert!(editor.set_portal_half_size(&portal_id, original).unwrap());
    assert_eq!(editor.index().portals[0].half_size, original);
}

#[test]
fn brush_hits_the_published_sample_position_at_large_origins() {
    let key = authored_index().spaces[0].scene.clone();
    let mut editor = open_editor(|read_key| {
        let bytes = source(read_key)?;
        if read_key != WORLD_INDEX_KEY && read_key != key {
            return Ok(bytes);
        }
        let mut record: Value = serde_json::from_slice(&bytes).unwrap();
        if read_key == WORLD_INDEX_KEY {
            record["spaces"][0]["bounds"]["max"][0] = json!(10_000_010.0);
        } else {
            record["terrain"]["origin"][0] = json!(10_000_000.0);
            record["terrain"]["spacing"] = json!(1.25);
            record["terrain"]["dimensions"] = json!([3, 2]);
            record["terrain"]["samples"]
                .as_array_mut()
                .unwrap()
                .truncate(6);
        }
        Ok(serde_json::to_vec(&record).unwrap())
    })
    .unwrap();
    let marked = [1, 0];
    let terrain = editor.scene("courtyard").unwrap().terrain.as_ref().unwrap();
    let [x, _, z] = terrain.sample_position(marked).unwrap();
    assert_eq!(x, 10_000_001.0);
    let brush = TerrainBrush {
        center: [x, z],
        radius: 0.1,
        edit: TerrainEdit::Paint { material: 42 },
    };
    assert!(editor.apply_terrain_brush("courtyard", brush).unwrap());
    let terrain = editor.scene("courtyard").unwrap().terrain.as_ref().unwrap();
    assert_eq!(terrain.sample(marked).unwrap().material, 42);
    assert_ne!(terrain.sample([2, 0]).unwrap().material, 42);
}
fn open_with_layer(layer: &Value) -> WorldEditor {
    let mut keys = Vec::new();
    let editor = open_editor_index(|key| {
        keys.push(key.to_owned());
        if key == USER_LAYER_KEY {
            Ok(serde_json::to_vec(layer).unwrap())
        } else {
            source(key)
        }
    })
    .unwrap();
    assert_eq!(keys, [WORLD_INDEX_KEY, USER_LAYER_KEY]);
    assert_eq!(editor.resident_scene_count(), 0);
    assert_eq!(editor.resident_terrain_sample_bytes(), 0);
    editor
}

fn inherited_placement(id: &str) -> Value {
    json!({
        "version": USER_LAYER_FORMAT_VERSION, "world": "portal-lab", "portals": [], "terrain_heights": [], "terrain_paint": [], "suns": [],
        "placements": [{ "space": "observatory", "id": id,
            "pose": { "translation": [-1.25, 0.9, -2.1], "rotation": [0.0,0.0,0.0,1.0] } }]
    })
}

#[test]
fn lazy_save_preserves_unvisited_entries_and_offscreen_history() {
    let inherited = inherited_placement("sculpture");
    let mut editor = open_with_layer(&inherited);
    let load = |editor: &WorldEditor| {
        editor
            .begin_scene_load("courtyard")
            .unwrap()
            .load(source)
            .unwrap()
    };
    let loaded = load(&editor);
    let key = &editor.index().space("courtyard").unwrap().scene;
    assert_eq!(loaded.raw_bytes(), source(key).unwrap().len());
    let terrain = loaded.scene().terrain.as_ref().unwrap();
    let coord = [15, 16];
    let [x, _, z] = terrain.sample_position(coord).unwrap();
    let before = terrain.sample(coord).unwrap();
    let brush = TerrainBrush {
        center: [x, z],
        radius: terrain.spacing * 0.25,
        edit: TerrainEdit::Height { delta: 0.25 },
    };
    let pose = Pose {
        translation: [-2.0, 0.8, 8.2],
        ..Pose::IDENTITY
    };
    assert!(editor.apply_terrain_brush("courtyard", brush).is_err());
    assert!(
        editor
            .set_placement_pose("courtyard", "obelisk", pose)
            .is_err()
    );
    assert!(editor.install_scene(loaded));
    assert!(editor.resident_terrain_sample_bytes() > 0);
    assert!(
        editor
            .set_placement_pose("courtyard", "obelisk", pose)
            .unwrap()
    );
    assert!(editor.apply_terrain_brush("courtyard", brush).unwrap());
    let Some(EditorChange::Terrain {
        pages: dirty,
        samples: forward,
        ..
    }) = editor.take_last_change()
    else {
        panic!("terrain edit")
    };
    let revision = editor.scene_revision("courtyard");
    let stale = editor.begin_scene_load("courtyard").unwrap();
    editor.evict_scene("courtyard");
    assert_eq!(editor.resident_terrain_sample_bytes(), 0);
    assert!(editor.undo());
    assert!(editor.scene_revision("courtyard") > revision);
    let Some(EditorChange::Terrain { pages, samples, .. }) = editor.take_last_change() else {
        panic!("offscreen terrain undo")
    };
    assert_eq!(pages, dirty);
    assert_eq!(
        samples,
        [TerrainSampleChange {
            coordinate: coord,
            before: forward[0].after,
            after: before
        }]
    );
    assert!(!editor.install_scene(stale.load(source).unwrap()));
    assert!(editor.undo());
    assert!(editor.redo());
    assert!(editor.redo());
    let mut reads = Vec::new();
    let mut saved = Vec::new();
    editor
        .publish_validated_user_layer(
            |key| {
                reads.push(key.to_owned());
                source(key)
            },
            |layer| layer.write(&mut saved),
        )
        .unwrap();
    assert_eq!(
        reads,
        [editor.index().space("observatory").unwrap().scene.as_str()]
    );
    assert_eq!(editor.resident_scene_count(), 0);
    let mut again = Vec::new();
    editor
        .publish_validated_user_layer(
            |key| panic!("repeated read of {key}"),
            |layer| layer.write(&mut again),
        )
        .unwrap();
    assert_eq!(again, saved);
    let layer: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(layer["placements"][1], inherited["placements"][0]);
    assert_eq!(layer["terrain_heights"][0]["coordinate"], json!(coord));
    let reopened = open_editor(|key| {
        if key == USER_LAYER_KEY {
            Ok(saved.clone())
        } else {
            source(key)
        }
    })
    .unwrap();
    assert!(editor.install_scene(load(&editor)));
    assert_eq!(editor.scene("courtyard"), reopened.scene("courtyard"));
    let courtyard = editor.scene("courtyard").unwrap();
    assert_eq!(
        courtyard.terrain.as_ref().unwrap().sample(coord),
        Some(forward[0].after)
    );
    assert_eq!(
        courtyard
            .placements
            .iter()
            .find(|p| p.id == "obelisk")
            .unwrap()
            .pose,
        pose
    );
}

#[test]
fn invalid_unvisited_overrides_leave_save_destination_untouched() {
    let mut editor = open_with_layer(&inherited_placement("missing-placement"));
    let previous = b"previous layer".to_vec();
    let mut output = previous.clone();
    let error = editor
        .publish_validated_user_layer(source, |layer| layer.write(&mut output))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(USER_LAYER_KEY) && error.contains("missing-placement"),
        "{error}"
    );
    assert_eq!(output, previous);
    assert_eq!(editor.resident_scene_count(), 0);
    assert!(editor.write_user_layer(&mut output).is_err());
    assert_eq!(output, previous);
}

#[test]
fn baseline_stays_bound_while_an_evicted_room_has_redo() {
    let mut editor = open_editor_index(source).unwrap();
    let load = |editor: &WorldEditor| {
        editor.begin_scene_load("courtyard").unwrap().load(|key| {
            let mut changed = source(key)?;
            changed.push(b' ');
            Ok(changed)
        })
    };
    let first = editor
        .begin_scene_load("courtyard")
        .unwrap()
        .load(source)
        .unwrap();
    assert!(editor.install_scene(first));
    let pose = Pose {
        translation: [-2.0, 0.8, 8.2],
        ..Pose::IDENTITY
    };
    assert!(
        editor
            .set_placement_pose("courtyard", "obelisk", pose)
            .unwrap()
    );
    editor.evict_scene("courtyard");
    assert!(
        load(&editor)
            .err()
            .unwrap()
            .to_string()
            .contains("baseline changed")
    );
    assert!(editor.undo());
    assert!(
        load(&editor)
            .err()
            .unwrap()
            .to_string()
            .contains("baseline changed")
    );
    let portal = editor.index().portals[0].id.clone();
    assert!(editor.set_portal_half_size(&portal, [1.1, 1.6]).unwrap());
    assert!(!editor.redo());
    assert!(editor.install_scene(load(&editor).unwrap()));
}

#[test]
fn an_older_request_cannot_reinstate_a_canonicalized_inherited_patch() {
    let mut inherited = inherited_placement("sculpture");
    let key = authored_index().space("observatory").unwrap().scene.clone();
    let mut scene = SpaceScene::from_bytes(&source(&key).unwrap()).unwrap();
    let sculpture = scene
        .placements
        .iter_mut()
        .find(|p| p.id == "sculpture")
        .unwrap();
    inherited["placements"][0]["pose"] = json!(sculpture.pose);
    sculpture.pose.translation[0] += 0.25;
    let replacement = serde_json::to_vec(&scene).unwrap();
    for validate_with_save in [true, false] {
        let mut editor = open_with_layer(&inherited);
        let delayed = editor.begin_scene_load("observatory").unwrap();
        let revision = editor.scene_revision("observatory");
        if validate_with_save {
            let mut saved = Vec::new();
            editor
                .publish_validated_user_layer(source, |layer| layer.write(&mut saved))
                .unwrap();
            let layer: Value = serde_json::from_slice(&saved).unwrap();
            assert_eq!(layer["placements"], json!([]));
            assert!(editor.scene_revision("observatory") > revision);
        } else {
            let current = editor
                .begin_scene_load("observatory")
                .unwrap()
                .load(source)
                .unwrap();
            assert!(editor.install_scene(current));
            assert_eq!(editor.scene_revision("observatory"), revision);
        }
        let stale = delayed.load(|_| Ok(replacement.clone())).unwrap();
        assert!(!editor.install_scene(stale));
        let fresh = editor
            .begin_scene_load("observatory")
            .unwrap()
            .load(|_| Ok(replacement.clone()))
            .unwrap();
        assert!(editor.install_scene(fresh));
        assert_eq!(editor.scene("observatory"), Some(&scene));
    }
}

#[test]
fn failed_multi_scene_save_revalidates_every_inherited_room_on_retry() {
    let mut inherited = inherited_placement("sculpture");
    inherited["placements"].as_array_mut().unwrap().push(json!({
        "space": "courtyard", "id": "obelisk",
        "pose": { "translation": [-2.0, 0.8, 8.2], "rotation": [0.0,0.0,0.0,1.0] }
    }));
    let mut editor = open_with_layer(&inherited);
    let courtyard = editor.index().space("courtyard").unwrap().scene.clone();
    let observatory = editor.index().space("observatory").unwrap().scene.clone();
    let mut serialized = Vec::new();
    let failure = editor
        .publish_validated_user_layer(source, |layer| -> Result<(), Box<dyn std::error::Error>> {
            layer.write(&mut serialized)?;
            Err(io::Error::other("failed to publish serialized layer").into())
        })
        .unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("failed to publish serialized layer")
    );
    let proposed: Value = serde_json::from_slice(&serialized).unwrap();
    assert_eq!(proposed["placements"].as_array().unwrap().len(), 2);
    assert_eq!(editor.scene_revision("courtyard"), 0);
    assert_eq!(editor.scene_revision("observatory"), 0);
    for (replaced, missing, expected_reads) in [
        (
            &observatory,
            "sculpture",
            vec![courtyard.as_str(), observatory.as_str()],
        ),
        (&courtyard, "obelisk", vec![courtyard.as_str()]),
    ] {
        let mut reads = Vec::new();
        let mut output = Vec::new();
        let error = editor
            .publish_validated_user_layer(
                |key| {
                    reads.push(key.to_owned());
                    let bytes = source(key)?;
                    if key == replaced {
                        let mut scene = SpaceScene::from_bytes(&bytes).unwrap();
                        scene.placements.retain(|placement| placement.id != missing);
                        Ok(serde_json::to_vec(&scene).unwrap())
                    } else {
                        Ok(bytes)
                    }
                },
                |layer| layer.write(&mut output),
            )
            .unwrap_err();
        assert!(error.to_string().contains(missing), "{error}");
        assert_eq!(reads, expected_reads);
        assert!(output.is_empty());
        assert_eq!(editor.scene_revision("courtyard"), 0);
        assert_eq!(editor.scene_revision("observatory"), 0);
        assert_eq!(editor.resident_scene_count(), 0);
    }

    struct FailedWriter;
    impl io::Write for FailedWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("destination full"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    assert!(
        editor
            .publish_validated_user_layer(source, |layer| layer.write(FailedWriter))
            .unwrap_err()
            .to_string()
            .contains("destination full")
    );
    assert_eq!(editor.scene_revision("courtyard"), 0);
    assert_eq!(editor.scene_revision("observatory"), 0);
    let mut reads = Vec::new();
    let mut saved = Vec::new();
    editor
        .publish_validated_user_layer(
            |key| {
                reads.push(key.to_owned());
                source(key)
            },
            |layer| layer.write(&mut saved),
        )
        .unwrap();
    assert_eq!(reads, [courtyard, observatory]);
    assert_eq!(editor.scene_revision("courtyard"), 1);
    assert_eq!(editor.scene_revision("observatory"), 1);
    assert_eq!(editor.resident_scene_count(), 0);
    let mut again = Vec::new();
    editor
        .publish_validated_user_layer(
            |key| panic!("unexpected read of {key}"),
            |layer| layer.write(&mut again),
        )
        .unwrap();
    assert_eq!(again, saved);
}
fn portal_index_with_layer(
    index: &WorldIndex,
    layer: Option<&Value>,
) -> Result<WorldEditor, WorldError> {
    open_editor_index(|key| match key {
        WORLD_INDEX_KEY => Ok(serde_json::to_vec(index).unwrap()),
        USER_LAYER_KEY => layer
            .map(|v| serde_json::to_vec(v).unwrap())
            .ok_or(io::ErrorKind::NotFound.into()),
        _ => panic!("portal edit opened a scene: {key}"),
    })
}

fn saved_portal_layer(editor: &WorldEditor) -> Value {
    let mut bytes = Vec::new();
    editor.write_user_layer(&mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn portal_links_merge_only_changed_fields_and_undo_as_one_command() {
    let mut base = authored_index();
    let original = base.portals[0].clone();
    let mut annex = base.space(&original.b.space).unwrap().clone();
    annex.id = "annex".into();
    annex.scene = "world/portal-lab/spaces/annex.json".into();
    base.spaces.push(annex);
    let mut editor = portal_index_with_layer(&base, None).unwrap();
    let mut target = original.b.clone();
    target.space = "annex".into();
    target.pose.translation[0] += 0.0625;

    assert!(
        editor
            .set_portal(
                &original.id,
                original.a.clone(),
                target.clone(),
                original.half_size
            )
            .unwrap()
    );
    let inherited = saved_portal_layer(&editor);
    assert_eq!(inherited["version"], USER_LAYER_FORMAT_VERSION);
    let [edit] = inherited["portals"].as_array().unwrap().as_slice() else {
        panic!("expected one sparse portal override");
    };
    assert_eq!(edit.as_object().unwrap().len(), 2);
    assert_eq!(edit["id"], original.id);
    let saved_b: PortalEndpoint = serde_json::from_value(edit["b"].clone()).unwrap();
    assert_eq!(saved_b, target);

    // An omitted endpoint and aperture track later changes in the authored base.
    base.portals[0].a.pose.translation[2] += 0.0625;
    base.portals[0].half_size = [1.125, 1.5];
    let mut expected = base.portals[0].clone();
    expected.b = target;
    let mut editor = portal_index_with_layer(&base, Some(&inherited)).unwrap();
    assert_eq!(editor.index().portals[0], expected);
    assert_eq!(saved_portal_layer(&editor), inherited);
    let mut swapped = expected.clone();
    // Either new side would conflict with the other side before the swap.
    std::mem::swap(&mut swapped.a, &mut swapped.b);
    swapped.half_size = [1.0, 1.25];
    assert!(
        editor
            .set_portal(
                &swapped.id,
                swapped.a.clone(),
                swapped.b.clone(),
                swapped.half_size
            )
            .unwrap()
    );
    assert_eq!(editor.take_last_change(), Some(EditorChange::Portal));
    assert!(
        !editor
            .set_portal(
                &swapped.id,
                swapped.a.clone(),
                swapped.b.clone(),
                swapped.half_size
            )
            .unwrap()
    );
    assert!(editor.undo());
    assert_eq!(editor.index().portals[0], expected);
    assert_eq!(saved_portal_layer(&editor), inherited);
    assert!(!editor.undo());
    assert!(editor.redo());
    assert_eq!(editor.index().portals[0], swapped);
    assert_eq!(editor.scene_revision(&swapped.a.space), 0);
    assert_eq!(editor.scene_revision(&swapped.b.space), 0);
    assert_eq!(editor.resident_scene_count(), 0);
    let saved = saved_portal_layer(&editor);
    let [edit] = saved["portals"].as_array().unwrap().as_slice() else {
        panic!("expected one complete portal override");
    };
    assert_eq!(edit.as_object().unwrap().len(), 4);
    assert_eq!(edit["id"], swapped.id);
    let saved_a: PortalEndpoint = serde_json::from_value(edit["a"].clone()).unwrap();
    let saved_b: PortalEndpoint = serde_json::from_value(edit["b"].clone()).unwrap();
    let saved_half_size: [f32; 2] = serde_json::from_value(edit["half_size"].clone()).unwrap();
    assert_eq!(saved_a, swapped.a);
    assert_eq!(saved_b, swapped.b);
    assert_eq!(saved_half_size, swapped.half_size);
    let reopened = portal_index_with_layer(&base, Some(&saved)).unwrap();
    assert_eq!(reopened.index().portals[0], swapped);
}

#[test]
fn invalid_endpoint_transactions_preserve_the_link_and_history() {
    let index = authored_index();
    let original = &index.portals[0];
    let mut editor = portal_index_with_layer(&index, None).unwrap();
    let mut same_space = original.b.clone();
    same_space.space.clone_from(&original.a.space);
    let mut missing = original.b.clone();
    missing.space = "absent".into();
    let mut nonunit = original.b.clone();
    nonunit.pose.rotation = [0.0; 4];
    let mut outside_corner = original.b.clone();
    outside_corner.pose.translation = index.space(&original.b.space).unwrap().bounds.max;
    for (b, half_size) in [
        (same_space, original.half_size),
        (missing, original.half_size),
        (nonunit, original.half_size),
        (outside_corner, original.half_size),
        (original.b.clone(), [100.0, 1.0]),
    ] {
        let mut moved = original.a.clone();
        moved.pose.translation[2] += 0.0625;
        assert!(
            editor
                .set_portal(&original.id, moved.clone(), b.clone(), half_size)
                .is_err()
        );
        let mut layer = saved_portal_layer(&editor);
        layer["portals"] = json!([{"id": original.id, "a": moved, "b": b, "half_size": half_size}]);
        assert!(portal_index_with_layer(&index, Some(&layer)).is_err());
        assert_eq!(&editor.index().portals[0], original);
        assert_eq!(editor.take_last_change(), None);
        assert!(!editor.undo());
    }
    for invalid in [
        json!({"id": original.id}),
        json!({"id": "unknown-portal", "a": original.a}),
        json!({"id": original.id, "b": null}),
        json!({"id": original.id, "half_size": null}),
        json!({"id": original.id,"frame_half_size":[9,9]}),
    ] {
        let mut layer = saved_portal_layer(&editor);
        layer["portals"] = json!([invalid]);
        assert!(portal_index_with_layer(&index, Some(&layer)).is_err());
    }
    let mut duplicate = saved_portal_layer(&editor);
    duplicate["portals"] = json!([
        {"id": original.id, "a": original.a},
        {"id": original.id, "b": original.b},
    ]);
    assert!(portal_index_with_layer(&index, Some(&duplicate)).is_err());
}
