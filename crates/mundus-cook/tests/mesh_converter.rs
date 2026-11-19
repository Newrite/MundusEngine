use std::collections::HashSet;
use std::io::Write;
use std::{fs, path::Path, process::Command};

use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::{MeshAsset, MeshGeometry, MeshVertex};
use serde_json::{Value, json};

#[test]
fn sculpture_conversion_is_deterministic_compact_and_addressable() {
    let scratch = tempfile::tempdir().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../data/portal-lab-mesh-sources/sculpture.json");
    let source_json: Value = serde_json::from_slice(&fs::read(&source).unwrap()).unwrap();
    let source_geometry: MeshGeometry =
        serde_json::from_value(source_json["geometry"].clone()).unwrap();

    let first = scratch.path().join("first");
    let second = scratch.path().join("second");
    for output in [&first, &second] {
        let result = convert(&source, output);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let descriptor = fs::read(first.join("mesh.json")).unwrap();
    assert_eq!(descriptor, fs::read(second.join("mesh.json")).unwrap());
    let asset: MeshAsset = serde_json::from_slice(&descriptor).unwrap();
    asset.validate().unwrap();
    assert_eq!(asset.lods.len(), 3);
    let loose_root = first.join("payload");
    let payload = fs::read(loose_root.join(&asset.key)).unwrap();
    assert_eq!(
        payload,
        fs::read(second.join("payload").join(&asset.key)).unwrap()
    );
    assert!(!convert(&source, &first).status.success());
    assert_eq!(descriptor, fs::read(first.join("mesh.json")).unwrap());
    assert_eq!(payload, fs::read(loose_root.join(&asset.key)).unwrap());

    let loose = Vfs::new(vec![Mount::loose(&loose_root).unwrap()]);
    let pack = scratch.path().join("pack");
    publish(&loose, &pack).unwrap();
    let packed = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let source_vertices: HashSet<_> = source_geometry
        .vertices
        .into_iter()
        .map(vertex_bits)
        .collect();
    for (level, lod) in asset.lods.iter().enumerate() {
        let range = asset.range(level).unwrap();
        let loose = loose
            .read_range_measured(&asset.key, range.clone())
            .unwrap();
        let packed = packed
            .read_range_measured(&asset.key, range.clone())
            .unwrap();
        assert_eq!(loose.bytes, packed.bytes);
        assert_eq!(loose.payload_bytes_read, range.end - range.start);
        assert_eq!(
            Some(packed.payload_bytes_read),
            Vfs::range_read_bound(range, asset.byte_len().unwrap())
        );
        if level > 0 {
            assert!(packed.payload_bytes_read < asset.byte_len().unwrap());
            assert!(lod.indices < asset.lods[level - 1].indices);
            assert!(lod.error >= asset.lods[level - 1].error);
        }

        let geometry = asset.decode_lod(level, &packed.bytes).unwrap();
        assert_eq!(
            geometry.indices.iter().collect::<HashSet<_>>().len(),
            geometry.vertices.len()
        );
        assert!(
            geometry
                .vertices
                .iter()
                .all(|&vertex| source_vertices.contains(&vertex_bits(vertex)))
        );
        // The cylindrical UV seam must have duplicated positions with both UV endpoint values.
        let seam_start: HashSet<_> = geometry
            .vertices
            .iter()
            .filter(|vertex| vertex.uv[0] == 0.0)
            .map(|&vertex| seam_bits(vertex))
            .collect();
        assert!(
            geometry
                .vertices
                .iter()
                .any(|&vertex| vertex.uv[0] == 1.0 && seam_start.contains(&seam_bits(vertex)))
        );
    }

    // Only the fine LOD intersects the damaged first integrity block.
    let shard = pack.join(format!("{}.raw", blake3::hash(&payload)));
    let mut file = fs::OpenOptions::new().write(true).open(shard).unwrap();
    file.write_all(&[payload[0] ^ 1]).unwrap();
    drop(file);
    assert!(
        packed
            .read_range(&asset.key, asset.range(0).unwrap())
            .is_err()
    );
    let coarse = packed
        .read_range(&asset.key, asset.range(2).unwrap())
        .unwrap();
    asset.decode_lod(2, &coarse).unwrap();
}

#[test]
fn invalid_sources_and_unsimplifiable_targets_leave_no_published_product() {
    let scratch = tempfile::tempdir().unwrap();
    let source_file = scratch.path().join("plane.json");
    let destination = scratch.path().join("result");
    let source = json!({
        "id": "plane",
        "key": "plane.mesh",
        "geometry": {
            "vertices": [
                {"position": [0, 0, 0], "normal": [0, 0, 1], "uv": [0, 0]},
                {"position": [1, 0, 0], "normal": [0, 0, 1], "uv": [1, 0]},
                {"position": [0, 1, 0], "normal": [0, 0, 1], "uv": [0, 1]},
                {"position": [1, 1, 0], "normal": [0, 0, 1], "uv": [1, 1]},
                {"position": [4, 4, 4], "normal": [0, 0, 1], "uv": [0, 0]}
            ],
            "indices": [0, 1, 2, 1, 3, 2]
        },
        "lod_targets": []
    });
    for (pointer, invalid_value, expected_error) in [
        ("/geometry/indices/0", json!(5), "mesh index"),
        (
            "/geometry/vertices/4/normal",
            json!([0, 0, 0]),
            "unit normal",
        ),
        ("/geometry/vertices/0/uv/0", json!(1e40), "non-finite UV"),
        (
            "/lod_targets",
            json!([{"triangles": 2, "error": 0.5}]),
            "LOD target",
        ),
        (
            "/lod_targets",
            json!([{"triangles": 1, "error": 0.5}]),
            "did not reduce",
        ),
    ] {
        let mut invalid = source.clone();
        *invalid.pointer_mut(pointer).unwrap() = invalid_value;
        fs::write(&source_file, serde_json::to_vec(&invalid).unwrap()).unwrap();
        let result = convert(&source_file, &destination);
        assert!(!result.status.success(), "{pointer}");
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(error.contains(expected_error), "{error}");
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
    }

    fs::write(&source_file, serde_json::to_vec(&source).unwrap()).unwrap();
    assert!(convert(&source_file, &destination).status.success());
    let asset: MeshAsset =
        serde_json::from_slice(&fs::read(destination.join("mesh.json")).unwrap()).unwrap();
    assert_eq!(asset.bounds.max, [1.0, 1.0, 0.0]);
    assert_eq!(asset.lods[0].vertices, 4);
}

fn convert(source: &Path, output: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mundus-cook"))
        .arg("mesh")
        .arg(source)
        .arg(output)
        .output()
        .unwrap()
}

fn vertex_bits(vertex: MeshVertex) -> [u32; 8] {
    let [x, y, z] = vertex.position;
    let [nx, ny, nz] = vertex.normal;
    let [u, v] = vertex.uv;
    [x, y, z, nx, ny, nz, u, v].map(f32::to_bits)
}

fn seam_bits(mut vertex: MeshVertex) -> [u32; 8] {
    vertex.uv[0] = 0.0;
    vertex_bits(vertex)
}
