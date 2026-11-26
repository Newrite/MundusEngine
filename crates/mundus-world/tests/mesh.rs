use mundus_world::{Bounds, MeshAsset, MeshLod, MeshVertex};

fn planar_asset() -> MeshAsset {
    MeshAsset {
        tangents: false,
        skin: None,
        id: "plane".into(),
        key: "world/geometry/plane.mesh".into(),
        bounds: Bounds {
            min: [0.0, 0.0, 0.0],
            max: [1.0, 1.0, 0.0],
        },
        lods: vec![
            MeshLod {
                vertices: 4,
                indices: 6,
                error: 0.0,
            },
            MeshLod {
                vertices: 3,
                indices: 3,
                error: 0.25,
            },
        ],
    }
}

fn triangle_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    for [x, y] in [[0.0f32, 0.0], [1.0, 0.0], [0.0, 1.0]] {
        for value in [x, y, 0.0, 0.0, 0.0, 1.0, x, y] {
            bytes.extend(value.to_le_bytes());
        }
    }
    for index in [0_u32, 1, 2] {
        bytes.extend(index.to_le_bytes());
    }
    bytes
}

#[test]
fn meshes_address_tight_lod_ranges_and_accept_planar_bounds() {
    let asset = planar_asset();
    asset.validate().unwrap();
    assert_eq!(asset.range(0), Some(0..152));
    assert_eq!(asset.range(1), Some(152..260));
    assert_eq!(asset.range(2), None);
    assert_eq!(asset.byte_len(), Some(260));

    let triangle = asset.decode_lod(1, &triangle_bytes()).unwrap();
    assert_eq!(triangle.indices, [0, 1, 2]);
    assert_eq!(
        triangle.vertices[1],
        MeshVertex {
            position: [1.0, 0.0, 0.0],
            normal: [0.0, 0.0, 1.0],
            uv: [1.0, 0.0]
        },
    );
}

#[test]
fn decoder_rejects_incomplete_or_corrupt_level_bytes() {
    let asset = planar_asset();
    let bytes = triangle_bytes();
    assert!(asset.decode_lod(0, &bytes).is_err());
    assert!(asset.decode_lod(1, &bytes[..107]).is_err());
    assert!(
        asset
            .decode_lod(1, &[bytes.as_slice(), &[0]].concat())
            .is_err()
    );
    for (offset, replacement, message) in [
        (0, f32::NAN.to_le_bytes(), "position"),
        (8, 1.0f32.to_le_bytes(), "position"),
        (20, f32::INFINITY.to_le_bytes(), "unit normal"),
        (20, 0.7f32.to_le_bytes(), "unit normal"),
        (24, f32::NAN.to_le_bytes(), "UV"),
        (96, 3_u32.to_le_bytes(), "index"),
    ] {
        let mut corrupted = bytes.clone();
        corrupted[offset..offset + 4].copy_from_slice(&replacement);
        let error = asset.decode_lod(1, &corrupted).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
}

#[test]
fn layout_validation_enforces_lod_counts_and_errors_with_wide_addresses() {
    let mut asset = planar_asset();
    asset.lods[0].error = 0.1;
    assert!(asset.validate().is_err());
    asset.lods[0].error = 0.0;
    // A representation can trade index work for cheaper material evaluation.
    asset.lods[1].indices = 9;
    asset.validate().unwrap();
    asset.lods[1].indices = 4;
    assert!(asset.validate().is_err());
    asset.lods[1].indices = 3;
    asset.lods[1].error = f32::INFINITY;
    assert!(asset.validate().is_err());
    asset.lods[1].error = 0.0;

    asset.lods[0] = MeshLod {
        vertices: u32::MAX,
        indices: u32::MAX,
        error: 0.0,
    };
    asset.validate().unwrap();
    assert_eq!(asset.range(0), Some(0..154_618_822_620));
    assert_eq!(asset.byte_len(), Some(154_618_822_728));
    assert!(asset.decode_lod(0, &[]).is_err());
}
