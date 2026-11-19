use mundus_world::{
    SpaceScene, TextureLayout, USER_LAYER_KEY, WORLD_INDEX_KEY, WorldEditor, WorldError, WorldIndex,
};
use serde_json::{Value, json};

const INDEX: &[u8] = include_bytes!("../../../data/portal-lab/world/portal-lab/index.json");
const COURTYARD: &[u8] =
    include_bytes!("../../../data/portal-lab/world/portal-lab/spaces/courtyard.json");

#[test]
fn mip_tails_follow_integer_halving_to_one_pixel() {
    let layout = TextureLayout::new(7, 3).unwrap();
    assert_eq!(layout.mip_count(), 3);
    assert_eq!(layout.byte_len(), 100);
    let coarse = layout.tail(1).unwrap();
    assert_eq!((coarse.width, coarse.height, coarse.mip_count), (3, 1, 2));
    assert_eq!(coarse.range, 84..100);
    assert_eq!(layout.tail(2).unwrap().range, 96..100);
    assert!(layout.tail(3).is_none());
    assert!(TextureLayout::new(0, 1).is_none());
    assert!(TextureLayout::new(u32::MAX, u32::MAX).is_none());
    assert_eq!(TextureLayout::new(1, 1).unwrap().byte_len(), 4);
}

#[test]
fn v1_index_and_scene_are_explicitly_rejected() {
    assert!(matches!(
        WorldIndex::from_bytes(br#"{"version":1}"#).unwrap_err(),
        WorldError::Version { found: 1, .. }
    ));
    assert!(matches!(
        SpaceScene::from_bytes(br#"{"version":1,"space":"empty","placements":[],"terrain":null}"#)
            .unwrap_err(),
        WorldError::Version { found: 1, .. }
    ));
    let error = WorldEditor::open(|key| match key {
        WORLD_INDEX_KEY => Ok(INDEX.to_vec()),
        USER_LAYER_KEY => Ok(br#"{"version":1}"#.to_vec()),
        _ => panic!("V1 user layer must be rejected before loading scenes"),
    })
    .err()
    .unwrap();
    assert!(
        matches!(error, WorldError::Resource { source, .. } if matches!(*source, WorldError::Version { found: 1, .. }))
    );
}

#[test]
fn rejects_invalid_texture_records_and_dangling_scene_references() {
    let base: Value = serde_json::from_slice(INDEX).unwrap();
    for (path, value) in [
        ("/textures/0/id", json!("MOSAIC")),
        ("/textures/1/id", base["textures"][0]["id"].clone()),
        ("/textures/0/key", json!("texture.png")),
        ("/textures/0/key", json!("a/../texture.rgba8")),
        ("/textures/1/key", base["textures"][0]["key"].clone()),
        (
            "/textures/1/key",
            json!("world/portal-lab/textures/mosaic.rgba8/other.rgba8"),
        ),
        ("/textures/0/width", json!(0)),
    ] {
        let mut invalid = base.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        assert!(
            WorldIndex::from_bytes(&serde_json::to_vec(&invalid).unwrap()).is_err(),
            "{path}"
        );
    }

    let scene = SpaceScene::from_bytes(COURTYARD).unwrap();
    let mut index = WorldIndex::from_bytes(INDEX).unwrap();
    index.check_scene(&scene).unwrap();
    index.textures.retain(|texture| texture.id != "mosaic");
    let error = index.check_scene(&scene).unwrap_err().to_string();
    assert!(
        error.contains("courtyard/portal-jamb-east references unknown texture \"mosaic\""),
        "{error}"
    );
}
