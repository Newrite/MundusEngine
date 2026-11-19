use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    SpaceScene, TerrainBrush, TerrainEdit, USER_LAYER_KEY, WORLD_INDEX_KEY, WorldEditor, WorldIndex,
};

#[test]
fn editor_layer_reaches_runtime_only_after_successful_cook() {
    let scratch = tempfile::tempdir().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layers = scratch.path().join("layers");
    let pack = scratch.path().join("pack");

    assert_products(cook(&source, &pack, None), 2, 0);
    assert_products(cook(&source, &pack, None), 0, 2);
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

    let authoring = Vfs::new(vec![Mount::loose(&source).unwrap()]);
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
    assert_eq!(
        WorldEditor::open(|key| authoring.read(key))
            .unwrap()
            .index()
            .portals[0]
            .half_size,
        new_size,
    );
    let competing_scene = layers.join(&courtyard.scene);
    fs::create_dir_all(competing_scene.parent().unwrap()).unwrap();
    fs::write(competing_scene, b"{}").unwrap();
    assert_products(cook(&source, &pack, Some(&layers)), 1, 1);
    assert_products(cook(&source, &pack, Some(&layers)), 0, 2);
    let new = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    assert_eq!(read_index(&new).portals[0].half_size, new_size);
    let new_scene = read_scene(&new, &courtyard.scene);
    let edited = new_scene
        .placements
        .iter()
        .find(|entry| entry.id == placement.id)
        .unwrap();
    assert_eq!(edited.pose.translation, moved.translation);
    let old_terrain = old_scene.terrain.unwrap();
    let new_terrain = new_scene.terrain.unwrap();
    for index in [16, 17, 18] {
        assert!(new_terrain.samples[index].height > old_terrain.samples[index].height);
    }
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
