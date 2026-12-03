use mundus_world::{TextureLayout, WorldIndex};
use serde_json::{Value, json};

const INDEX: &[u8] = include_bytes!("../../../data/portal-lab/world/portal-lab/index.json");
const INLINE_MESH_BASE: &str = "test-inline-mesh";

fn world_with_inline_mesh() -> Value {
    let mut world: Value = serde_json::from_slice(INDEX).unwrap();
    let mesh = world["meshes"][0]["id"].clone();
    world["base_objects"].as_array_mut().unwrap().push(json!({
        "id": INLINE_MESH_BASE,
        "geometry": { "kind": "mesh", "mesh": mesh },
        "color": [1.0, 1.0, 1.0],
    }));
    world
}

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

#[test]
fn material_slots_require_the_declared_encoding_and_normal_frame() {
    let mut world = world_with_inline_mesh();
    let base = world["base_objects"]
        .as_array()
        .unwrap()
        .iter()
        .position(|b| b["id"] == INLINE_MESH_BASE)
        .unwrap();
    let tex = world["textures"][0]["id"].clone();
    world["base_objects"][base]["normal_texture"] = tex;
    assert!(
        WorldIndex::from_bytes(&serde_json::to_vec(&world).unwrap())
            .unwrap_err()
            .to_string()
            .contains("NormalXy")
    );
    world["textures"].as_array_mut().unwrap().push(json!({
        "id":"normal", "key":"normal.rg8", "format":"normal_xy", "width":3,"height":1
    }));
    world["base_objects"][base]["normal_texture"] = json!("normal");
    assert!(
        WorldIndex::from_bytes(&serde_json::to_vec(&world).unwrap())
            .unwrap_err()
            .to_string()
            .contains("requires tangents")
    );
    let mesh_id = world["base_objects"][base]["geometry"]["mesh"].clone();
    let mesh = world["meshes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|m| m["id"] == mesh_id)
        .unwrap();
    mesh["tangents"] = json!(true);
    assert!(WorldIndex::from_bytes(&serde_json::to_vec(&world).unwrap()).is_ok());
}

#[test]
fn mesh_lod_materials_replace_the_complete_surface_and_validate_the_tier() {
    let mut world = world_with_inline_mesh();
    let base = world["base_objects"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|base| base["id"] == INLINE_MESH_BASE)
        .unwrap();
    base["alpha"] = json!({ "mode": "mask", "cutoff": 0.5 });
    base["base_color_texture"] = json!("mosaic");
    base["lod_materials"] = json!({ "2": { "color": [0.2, 0.3, 0.4] } });
    let parsed = WorldIndex::from_bytes(&serde_json::to_vec(&world).unwrap()).unwrap();
    let base = parsed
        .base_objects
        .iter()
        .find(|base| base.id == INLINE_MESH_BASE)
        .unwrap();
    assert_eq!(base.material_at(0), base.material_at(1));
    assert_eq!(base.material_at(0).base_color_texture, Some("mosaic"));
    assert!(base.material_at(2).alpha.is_opaque());
    assert_eq!(base.material_at(2).base_color_texture, None);

    let base = world["base_objects"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|base| base["id"] == INLINE_MESH_BASE)
        .unwrap();
    base["lod_materials"] = json!({ "3": { "color": [0.2, 0.3, 0.4] } });
    assert!(WorldIndex::from_bytes(&serde_json::to_vec(&world).unwrap()).is_err());
}
