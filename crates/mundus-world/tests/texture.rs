use mundus_world::{TextureLayout, WorldIndex};
use serde_json::{Value, json};

const INDEX: &[u8] = include_bytes!("../../../data/portal-lab/world/portal-lab/index.json");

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
fn rejects_invalid_texture_records_and_dangling_base_references() {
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

    let mut invalid = base;
    let textures = invalid["textures"].as_array_mut().unwrap();
    textures.retain(|texture| texture["id"] != "mosaic");
    let error = WorldIndex::from_bytes(&serde_json::to_vec(&invalid).unwrap())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(
            "base object courtyard-portal-jamb-east references unknown texture \"mosaic\""
        ),
        "{error}"
    );
}
