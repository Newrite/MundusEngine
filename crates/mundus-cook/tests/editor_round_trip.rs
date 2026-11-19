use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    PlacementMarker, SpaceScene, TerrainBrush, TerrainEdit, TextureLayout, USER_LAYER_KEY,
    WORLD_INDEX_KEY, WorldEditor, WorldIndex,
};

#[test]
fn editor_layer_reaches_runtime_only_after_successful_cook() {
    let scratch = tempfile::tempdir().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layers = scratch.path().join("layers");
    let pack = scratch.path().join("pack");

    assert_products(cook(&source, &pack, None), 2, 0);
    let catalog = fs::read(pack.join("active.idx")).unwrap();
    assert_products(cook(&source, &pack, None), 0, 2);
    assert_eq!(fs::read(pack.join("active.idx")).unwrap(), catalog);
    let product = fs::read_dir(pack.join(".cook-cache"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    fs::write(product.path(), b"interrupted product").unwrap();
    assert_products(cook(&source, &pack, None), 1, 1);
    let old = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let original = read_index(&old);
    let portal_id = &original.portals[0].id;
    let courtyard = original
        .spaces
        .iter()
        .find(|space| space.id == "courtyard")
        .unwrap();
    let old_scene = read_scene(&old, &courtyard.scene);
    let placement = old_scene
        .placements
        .iter()
        .find(|entry| entry.id == "basin-orb")
        .unwrap();
    let mut moved = placement.pose;
    moved.translation[1] += 0.25;
    let new_size = [
        original.portals[0].half_size[0] * 0.8,
        original.portals[0].half_size[1],
    ];

    let sculpture = old_scene
        .placements
        .iter()
        .find(|entry| entry.id == "sculpture-west")
        .unwrap();
    let other_sculpture = old_scene
        .placements
        .iter()
        .find(|entry| entry.id == "sculpture-east")
        .unwrap();
    assert_eq!(sculpture.base, other_sculpture.base);
    assert_eq!(sculpture.marker, Some(PlacementMarker::Inspectable));
    let mut sculpture_pose = sculpture.pose;
    sculpture_pose.translation[1] += 0.2;

    let authoring = Vfs::new(vec![Mount::loose(&source).unwrap()]);
    let authored_scene = read_scene(&authoring, &courtyard.scene);
    assert_texture_payloads(&original, &authoring, &old);
    let mut editor = WorldEditor::open(|key| authoring.read(key)).unwrap();
    assert!(editor.set_portal_half_size(portal_id, new_size).unwrap());
    assert!(editor.undo());
    assert_eq!(
        editor.index().portals[0].half_size,
        original.portals[0].half_size
    );
    assert!(editor.redo());
    assert!(
        editor
            .set_placement_pose("courtyard", &placement.id, moved)
            .unwrap()
    );
    assert!(editor.undo());
    assert!(editor.redo());
    assert!(
        editor
            .set_placement_pose("courtyard", &sculpture.id, sculpture_pose)
            .unwrap()
    );
    assert!(
        editor
            .apply_terrain_brush(
                "courtyard",
                TerrainBrush {
                    center: [6.0, 5.0],
                    radius: 1.2,
                    edit: TerrainEdit::Height { delta: 0.25 },
                }
            )
            .unwrap()
    );

    assert!(
        editor
            .apply_terrain_brush(
                "courtyard",
                TerrainBrush {
                    center: [6.0, 5.0],
                    radius: 1.2,
                    edit: TerrainEdit::Paint { material: 4 },
                },
            )
            .unwrap()
    );

    let overlay = layers.join(USER_LAYER_KEY);
    fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    editor
        .write_user_layer(fs::File::create(&overlay).unwrap())
        .unwrap();
    drop(editor);

    let authoring = Vfs::new(vec![
        Mount::loose(&source).unwrap(),
        Mount::loose(&layers).unwrap(),
    ]);
    let reopened = WorldEditor::open(|key| authoring.read(key)).unwrap();
    assert_eq!(reopened.index().portals[0].half_size, new_size);
    let mut expected_sculpture = sculpture.clone();
    expected_sculpture.pose = sculpture_pose;
    let reloaded = reopened
        .scene("courtyard")
        .unwrap()
        .placements
        .iter()
        .find(|entry| entry.id == sculpture.id)
        .unwrap();
    assert_eq!(reloaded, &expected_sculpture);
    let competing_scene = layers.join(&courtyard.scene);
    fs::create_dir_all(competing_scene.parent().unwrap()).unwrap();
    fs::write(competing_scene, b"{}").unwrap();
    assert_products(cook(&source, &pack, Some(&layers)), 1, 1);
    assert_products(cook(&source, &pack, Some(&layers)), 0, 2);
    let new = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let new_index = read_index(&new);
    assert_eq!(new_index.portals[0].half_size, new_size);
    assert_eq!(new_index.textures, original.textures);
    assert_eq!(new_index.base_objects, original.base_objects);
    assert_eq!(new_index.meshes, original.meshes);
    assert_texture_payloads(&new_index, &authoring, &new);
    let new_scene = read_scene(&new, &courtyard.scene);
    assert!(new_scene.sun.unwrap().shadows);
    assert_ne!(
        new_scene.water_surfaces[1].vertices[0][1],
        new_scene.water_surfaces[1].vertices[4][1]
    );
    assert_eq!(new_scene.sun, authored_scene.sun);
    assert_eq!(new_scene.water_surfaces, authored_scene.water_surfaces);
    assert_eq!(new_scene.grass_patches, authored_scene.grass_patches);
    let observatory_key = &original.space("observatory").unwrap().scene;
    let observatory = read_scene(&new, observatory_key);
    assert!(!observatory.sun.unwrap().shadows);
    assert_eq!(observatory, read_scene(&old, observatory_key));
    let edited = new_scene
        .placements
        .iter()
        .find(|entry| entry.id == placement.id)
        .unwrap();
    assert_eq!(edited.pose.translation, moved.translation);
    let repacked = new_scene
        .placements
        .iter()
        .find(|entry| entry.id == sculpture.id)
        .unwrap();
    assert_eq!(repacked, &expected_sculpture);
    let unedited = new_scene
        .placements
        .iter()
        .find(|entry| entry.id == other_sculpture.id)
        .unwrap();
    assert_eq!(unedited, other_sculpture);
    let old_terrain = old_scene.terrain.unwrap();
    let new_terrain = new_scene.terrain.unwrap();
    for index in [16, 17, 18] {
        assert!(new_terrain.samples[index].height > old_terrain.samples[index].height);
    }
    let before = old_terrain.surface_at([6.0, 5.0]).unwrap();
    let after = new_terrain.surface_at([6.0, 5.0]).unwrap();
    assert_eq!(before.material, 2);
    assert_eq!(after.material, 4);
    assert!(after.height > before.height);
    assert!(
        new_scene
            .grass_patches
            .iter()
            .any(|patch| { patch.terrain_materials.contains(&before.material) })
    );
    assert!(new_scene.grass_patches.iter().all(|patch| {
        !patch.terrain_materials.is_empty() && !patch.terrain_materials.contains(&after.material)
    }));
    assert_eq!(
        read_index(&old).portals[0].half_size,
        original.portals[0].half_size
    );

    fs::write(&overlay, b"invalid overlay").unwrap();
    let failure = cook(&source, &pack, Some(&layers));
    assert!(!failure.status.success());
    let still_current = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    assert_eq!(read_index(&still_current).portals[0].half_size, new_size);
}

#[test]
fn warmed_scene_cache_keeps_valid_textures_and_rejects_invalid_payloads_or_references() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    let pack = scratch.path().join("pack");
    let authoring = copy_fixture(&source);
    let index_path = source.join(WORLD_INDEX_KEY);
    let mut index = read_index(&authoring);
    let texture_key = index.textures[0].key.clone();
    let texture_path = source.join(&texture_key);

    assert_products(cook(&source, &pack, None), 2, 0);
    index.textures[0].width = 32;
    index.textures[0].height = 12;
    fs::write(&index_path, serde_json::to_vec(&index).unwrap()).unwrap();
    let bytes = vec![127; TextureLayout::new(32, 12).unwrap().byte_len() as usize];
    fs::write(&texture_path, &bytes).unwrap();
    let result = cook(&source, &pack, None);
    assert_products(result, 0, 2);
    let catalog = fs::read(pack.join("active.idx")).unwrap();
    let updated = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    assert_eq!(read_index(&updated).textures, index.textures);
    assert_eq!(updated.read(&texture_key).unwrap(), bytes);

    for invalid_length in [bytes.len() - 1, bytes.len() + 1] {
        fs::write(&texture_path, vec![0; invalid_length]).unwrap();
        let result = cook(&source, &pack, None);
        assert!(!result.status.success());
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(error.contains(&texture_key), "{error}");
        assert!(error.contains("payload bytes"), "{error}");
        assert_eq!(fs::read(pack.join("active.idx")).unwrap(), catalog);
    }

    fs::remove_file(&texture_path).unwrap();
    let result = cook(&source, &pack, None);
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(error.contains(&texture_key), "{error}");
    assert_eq!(fs::read(pack.join("active.idx")).unwrap(), catalog);

    fs::write(&texture_path, bytes).unwrap();
    index.textures[0].id = "renamed".to_owned();
    fs::write(index_path, serde_json::to_vec(&index).unwrap()).unwrap();
    let result = cook(&source, &pack, None);
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("references unknown texture \"mosaic\""),
        "{error}"
    );
    assert_eq!(fs::read(pack.join("active.idx")).unwrap(), catalog);
}

#[test]
fn warmed_scene_cache_rechecks_only_scenes_using_changed_mesh_bounds() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    let pack = scratch.path().join("pack");
    let authoring = copy_fixture(&source);
    let index_path = source.join(WORLD_INDEX_KEY);
    let mut index = read_index(&authoring);
    let mesh = index
        .meshes
        .iter_mut()
        .find(|mesh| mesh.id == "obelisk")
        .unwrap();
    let key = mesh.key.clone();
    let path = source.join(&key);
    let payload = authoring.read(&key).unwrap();

    assert_products(cook(&source, &pack, None), 2, 0);
    assert_products(cook(&source, &pack, None), 0, 2);
    let packed = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    assert_eq!(packed.read(&key).unwrap(), payload);

    // The obelisk has no observatory placement.
    mesh.bounds.max[0] += 0.1;
    fs::write(&index_path, serde_json::to_vec(&index).unwrap()).unwrap();
    assert_products(cook(&source, &pack, None), 1, 1);
    assert_products(cook(&source, &pack, None), 0, 2);
    let catalog = fs::read(pack.join("active.idx")).unwrap();
    for invalid_length in [payload.len() - 1, payload.len() + 1] {
        fs::write(&path, vec![0; invalid_length]).unwrap();
        let failure = cook(&source, &pack, None);
        assert!(!failure.status.success());
        let error = String::from_utf8_lossy(&failure.stderr);
        assert!(
            error.contains(&key) && error.contains("payload bytes"),
            "{error}"
        );
        assert_eq!(fs::read(pack.join("active.idx")).unwrap(), catalog);
    }
    fs::write(&path, &payload).unwrap();

    let mesh = index
        .meshes
        .iter_mut()
        .find(|mesh| mesh.id == "obelisk")
        .unwrap();
    mesh.bounds.max[0] = 16.0;
    fs::write(&index_path, serde_json::to_vec(&index).unwrap()).unwrap();
    let failure = cook(&source, &pack, None);
    assert!(!failure.status.success());
    let error = String::from_utf8_lossy(&failure.stderr);
    assert!(
        error.contains("courtyard/obelisk extends outside its space"),
        "{error}"
    );
    assert_eq!(fs::read(pack.join("active.idx")).unwrap(), catalog);
}

fn copy_fixture(destination: &Path) -> Vfs {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let authoring = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
    for key in authoring.keys().unwrap() {
        let path = destination.join(&key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, authoring.read(&key).unwrap()).unwrap();
    }
    authoring
}

fn assert_texture_payloads(index: &WorldIndex, loose: &Vfs, packed: &Vfs) {
    assert_eq!(index.textures.len(), 2);
    for texture in &index.textures {
        let layout = TextureLayout::new(texture.width, texture.height).unwrap();
        assert_eq!(
            packed.resource_len(&texture.key).unwrap(),
            layout.byte_len()
        );
        for first_mip in 0..layout.mip_count() {
            let range = layout.tail(first_mip).unwrap().range;
            let source = loose
                .read_range_measured(&texture.key, range.clone())
                .unwrap();
            let cooked = packed
                .read_range_measured(&texture.key, range.clone())
                .unwrap();
            assert_eq!(source.bytes, cooked.bytes);
            assert_eq!(source.payload_bytes_read, range.end - range.start);
            assert_eq!(
                Some(cooked.payload_bytes_read),
                Vfs::range_read_bound(range, layout.byte_len())
            );
        }
    }
}

fn cook(source: &Path, pack: &Path, layers: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mundus-cook"));
    command.arg(source).arg(pack);
    if let Some(layers) = layers {
        command.arg(layers);
    }
    command.output().unwrap()
}

fn assert_products(output: Output, built: usize, reused: usize) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr),
    );
    let output = String::from_utf8_lossy(&output.stdout);
    let expected = format!("Scene products built={built} reused={reused}.");
    assert!(output.contains(&expected), "{output}");
}

fn read_index(vfs: &Vfs) -> WorldIndex {
    WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap()
}

fn read_scene(vfs: &Vfs, key: &str) -> SpaceScene {
    SpaceScene::from_bytes(&vfs.read(key).unwrap()).unwrap()
}
