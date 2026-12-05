use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use mundus_world::{BaseAlpha, TextureFormat};
use serde_json::{Value, json};

use super::{GlbSurface, import_glb, import_png, inspect_glb, json_memory_charge};

fn inspect(bytes: &[u8]) -> std::io::Result<GlbSurface> {
    inspect_glb(bytes, u64::MAX)
}

#[test]
fn import_static_glb_preserves_geometry_and_reads_authored_surface() {
    let bytes = fixture_glb(|_| {});
    let (mesh, payload) = import_glb(&bytes, "test", "resources/test.mesh", u64::MAX).unwrap();
    let geom = mesh.decode_lod(0, &payload).unwrap();
    assert_eq!(geom.vertices[0].position, [2.0, 3.0, 4.0]);
    assert_eq!(geom.vertices[1].position, [0.0, 3.0, 4.0]);
    assert_eq!(geom.vertices[2].position, [2.0, 6.0, 4.0]);
    assert_eq!(geom.vertices[1].uv, [1.0, 0.0]);
    assert_eq!(geom.vertices[2].normal, [0.0, 0.0, 1.0]);
    assert_eq!(geom.indices, [0, 2, 1]);
    let surface = inspect(&bytes).unwrap();
    assert_eq!(surface.slot.as_deref(), Some("stone"));
    assert_eq!(surface.base_color_uri.as_deref(), Some("../granite.png"));
    assert!((surface.color[0] - 0.735357).abs() < 0.00001);
    assert_eq!(surface.alpha, BaseAlpha::Blend { opacity: 0.25 });
    assert_eq!(surface.metallic_roughness, [0.125, 0.9]);
}

#[test]
fn geometry_receipt_tracks_geometry_and_ignores_surface_changes() {
    let original = inspect(&fixture_glb(|_| {})).unwrap();
    let edited = inspect(&fixture_glb(|doc| {
        doc["materials"][0]["pbrMetallicRoughness"]["baseColorFactor"][0] = json!(0.75);
        doc["images"][0]["uri"] = json!("other.png");
    }))
    .unwrap();
    assert_ne!(original.color, edited.color);
    assert_ne!(original.base_color_uri, edited.base_color_uri);
    assert_eq!(original.geometry_fingerprint, edited.geometry_fingerprint);

    let moved = inspect(&fixture_glb(|doc| {
        doc["nodes"][0]["translation"][0] = json!(3.0);
    }))
    .unwrap();
    assert_ne!(original.geometry_fingerprint, moved.geometry_fingerprint);

    let mut padded = fixture_glb(|_| {});
    let json_len = u32::from_le_bytes(padded[12..16].try_into().unwrap()) as usize;
    let bin_start = 28 + json_len;
    padded[bin_start + 12..bin_start + 16].copy_from_slice(&123_f32.to_le_bytes());
    assert_eq!(
        original.geometry_fingerprint,
        inspect(&padded).unwrap().geometry_fingerprint
    );
    padded[bin_start + 16..bin_start + 20].copy_from_slice(&2_f32.to_le_bytes());
    assert_ne!(
        original.geometry_fingerprint,
        inspect(&padded).unwrap().geometry_fingerprint
    );
}

#[test]
fn rejects_ranges_past_the_glb_buffer() {
    let bytes = fixture_glb(|doc| doc["accessors"][0]["count"] = json!(u64::MAX));
    let err = import_glb(&bytes, "test", "resources/test.mesh", u64::MAX).unwrap_err();
    assert!(err.to_string().contains("range"), "{err}");
}

#[test]
fn import_png_matches_tight_texture_layout() {
    let mut bytes = Vec::new();
    let pixels = [255, 0, 0, 255].repeat(6);
    PngEncoder::new(&mut bytes)
        .write_image(&pixels, 3, 2, ExtendedColorType::Rgba8)
        .unwrap();
    let (asset, payload) = import_png(
        &bytes,
        "test",
        "resources/test.rgba8",
        TextureFormat::BaseColorSrgb,
        u64::MAX,
    )
    .unwrap();
    let layout = asset.layout().unwrap();
    assert_eq!((asset.width, asset.height, layout.mip_count()), (3, 2, 2));
    assert_eq!(&payload[..24], pixels);
    assert_eq!(&payload[24..], [255, 0, 0, 255]);
    assert_eq!(payload.len() as u64, layout.byte_len());
}

#[test]
fn rejects_static_models_that_exceed_available_preparation_memory() {
    let bytes = fixture_glb(|doc| {
        doc["nodes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"mesh": 0}));
        doc["scenes"][0]["nodes"] = json!([0, 1]);
    });
    let source = gltf::binary::Glb::from_slice(&bytes).unwrap();
    let available_bytes = json_memory_charge(&source.json) + 400;
    let err = import_glb(&bytes, "test", "resources/test.mesh", available_bytes).unwrap_err();
    assert!(
        err.to_string().contains("geometry and packed output"),
        "{err}"
    );
}

#[test]
fn rejects_glb_metadata_above_available_preparation_memory() {
    let err = inspect_glb(&fixture_glb(|_| {}), 8).unwrap_err();
    assert!(err.to_string().contains("GLB metadata"), "{err}");
}

#[test]
fn rejects_glb_with_repeat_sampler() {
    let bytes = fixture_glb(|doc| doc["samplers"][0]["wrapS"] = json!(10497));
    let err = inspect(&bytes).unwrap_err();
    assert!(err.to_string().contains("clamp sampler"), "{err}");
}

fn fixture_glb(edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut bin: Vec<u8> = [
        // Positions with padding, normals, UVs.
        0_f32, 0., 0., -1., 1., 0., 0., -1., 0., 1., 0., -1., 0., 0., 1., 0., 0., 1., 0., 0., 1.,
        0., 0., 1., 0., 0., 1.,
    ]
    .into_iter()
    .flat_map(f32::to_le_bytes)
    .collect();
    bin.extend([0_u16, 1, 2, 0].into_iter().flat_map(u16::to_le_bytes));
    let mut doc = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0, "translation": [2,3,4], "scale": [-2,3,1] }],
        "meshes": [{ "primitives": [{
            "attributes": {"POSITION": 0,"NORMAL": 1,"TEXCOORD_0": 2},
            "indices": 3,
            "material": 0
        }]}],
        "materials": [{
            "extras": {"mundus":{"slot":"stone"}},
            "pbrMetallicRoughness": {
                "baseColorTexture":{"index":0},
                "baseColorFactor":[0.5, 1.0, 1.0, 0.25],
                "metallicFactor":0.125,
                "roughnessFactor":0.9
            },
            "alphaMode": "BLEND"
        }],
        "textures": [{ "source": 0, "sampler": 0 }],
        "samplers": [{ "wrapS": 33071, "wrapT": 33071 }],
        "images": [{ "uri": "../granite.png" }],
        "buffers": [{ "byteLength": bin.len()-2 }],
        "bufferViews": [
            { "buffer":0, "byteOffset":0, "byteLength":48, "byteStride":16 },
            { "buffer":0, "byteOffset":48, "byteLength":36 },
            { "buffer":0, "byteOffset":84, "byteLength":24 },
            { "buffer":0, "byteOffset":108, "byteLength":6 }
        ],
        "accessors": [
            { "bufferView":0, "componentType":5126, "count":3, "type":"VEC3",
              "min":[0,0,0], "max":[1,1,0] },
            { "bufferView":1, "componentType":5126, "count":3, "type":"VEC3" },
            { "bufferView":2, "componentType":5126, "count":3, "type":"VEC2" },
            { "bufferView":3, "componentType":5123, "count":3, "type":"SCALAR" }
        ]
    });
    edit(&mut doc);
    let mut doc = serde_json::to_vec(&doc).unwrap();
    doc.resize(doc.len().next_multiple_of(4), b' ');
    let mut bytes = b"glTF".to_vec();
    bytes.extend(2_u32.to_le_bytes());
    bytes.extend(((12 + 8 + doc.len() + 8 + bin.len()) as u32).to_le_bytes());
    bytes.extend((doc.len() as u32).to_le_bytes());
    bytes.extend(b"JSON");
    bytes.extend(doc);
    bytes.extend((bin.len() as u32).to_le_bytes());
    bytes.extend(b"BIN\0");
    bytes.extend(bin);
    bytes
}
