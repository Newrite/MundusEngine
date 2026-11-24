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
    let shipped_rigid = fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../data/portal-lab")
            .join(&asset.key),
    )
    .unwrap();
    assert_eq!(blake3::hash(&payload), blake3::hash(&shipped_rigid));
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

#[test]
fn authored_static_lods_round_trip_their_own_triangles_and_reject_invalid_chains() {
    let scratch = tempfile::tempdir().unwrap();
    let file = scratch.path().join("card.json");
    let geometry = |positions: &[[f32; 2]], indices: &[u32]| {
        let vertices: Vec<_> = positions
            .iter()
            .map(|&[x, y]| json!({"position":[x,y,0], "normal":[0,0,1], "uv":[x,y]}))
            .collect();
        json!({"vertices":vertices, "indices":indices, "skin":null})
    };
    let detail = geometry(
        &[[0., 0.], [1., 0.], [1., 1.], [0., 1.], [0.5, 0.5], [2., 2.]],
        &[0, 1, 4, 1, 2, 4, 2, 3, 4, 3, 0, 4],
    );
    let mid = geometry(
        &[[0., 0.], [1., 0.], [0.8, 1.], [0.2, 1.]],
        &[0, 1, 2, 0, 2, 3],
    );
    let coarse = geometry(&[[0., 0.], [1., 0.], [0.45, 1.], [0.4, 0.4]], &[0, 1, 2]);
    let source = json!({
        "id":"card", "key":"meshes/card.mesh", "geometry":detail,
        "authored_lods":[{"geometry":mid,"error":0.2},{"geometry":coarse,"error":0.5}]
    });
    fs::write(&file, serde_json::to_vec(&source).unwrap()).unwrap();
    let output = scratch.path().join("product");
    let result = convert(&file, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let asset: MeshAsset =
        serde_json::from_slice(&fs::read(output.join("mesh.json")).unwrap()).unwrap();
    let payload = fs::read(output.join("payload").join(&asset.key)).unwrap();
    assert_eq!(asset.byte_len(), Some(payload.len() as u64));
    assert_eq!(asset.bounds.max, [1., 1., 0.]);
    assert_eq!(asset.lods.len(), 3);
    for (level, (vertices, indices, error)) in [(5, 12, 0.0), (4, 6, 0.2), (3, 3, 0.5)]
        .into_iter()
        .enumerate()
    {
        let lod = asset.lods[level];
        assert_eq!(
            (lod.vertices, lod.indices, lod.error),
            (vertices, indices, error)
        );
        let range = asset.range(level).unwrap();
        let actual = asset
            .decode_lod(level, &payload[range.start as usize..range.end as usize])
            .unwrap();
        let authored = if level == 0 {
            &source["geometry"]
        } else {
            &source["authored_lods"][level - 1]["geometry"]
        };
        let expected: MeshGeometry = serde_json::from_value(authored.clone()).unwrap();
        let triangles = |mesh: &MeshGeometry| {
            let (indices, remainder) = mesh.indices.as_chunks::<3>();
            assert!(remainder.is_empty());
            let mut faces: Vec<_> = indices
                .iter()
                .map(|triangle| triangle.map(|index| vertex_bits(mesh.vertices[index as usize])))
                .collect();
            faces.sort_unstable();
            faces
        };
        assert_eq!(triangles(&actual), triangles(&expected));
    }

    let skin = json!({"influences":[], "rig":{"joints":[], "tracks":[], "duration":1}});
    let invalid_output = scratch.path().join("invalid");
    for (path, value, why) in [
        (
            "/lod_targets",
            json!([{"triangles":1,"error":1}]),
            "cannot both",
        ),
        ("/geometry/skin", skin.clone(), "static geometry"),
        ("/authored_lods/1/geometry/skin", skin, "static geometry"),
        ("/authored_lods/1/error", json!(0.1), "LOD order"),
        ("/authored_lods/0/error", json!(1e40), "mesh LOD"),
        (
            "/authored_lods/1/geometry/indices",
            json!([0, 1, 2, 0, 2, 1]),
            "LOD order",
        ),
        (
            "/authored_lods/1/geometry/indices/0",
            json!(4),
            "mesh index",
        ),
        (
            "/authored_lods/1/geometry/vertices/3/normal",
            json!([0, 0, 0]),
            "unit normal",
        ),
        (
            "/authored_lods/1/geometry/vertices/2/position",
            json!([1.5, 1, 0]),
            "outside its bounds",
        ),
    ] {
        let mut invalid = source.clone();
        invalid["lod_targets"] = json!([]);
        *invalid.pointer_mut(path).unwrap() = value;
        fs::write(&file, serde_json::to_vec(&invalid).unwrap()).unwrap();
        let result = convert(&file, &invalid_output);
        let message = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && message.contains(why),
            "{path}: {message}"
        );
        assert!(!invalid_output.exists());
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 2);
    }
}

#[test]
fn compacted_skin_round_trips_from_a_pack_with_the_original_vertex_associations() {
    let scratch = tempfile::tempdir().unwrap();
    let file = scratch.path().join("skin.json");
    let output = scratch.path().join("output");
    let pose = |p| json!({"translation": p, "rotation": [0,0,0,1]});
    let positions = [[10, 9, 8], [2, 1, 0], [1, 0, 0], [0, 1, 0]];
    let vertices: Vec<_> = positions
        .iter()
        .map(|p| json!({"position":p,"normal":[0,0,1],"uv":[0,0]}))
        .collect();
    let influences: Vec<_> = (0..4)
        .map(|i| {
            let w = i as f32 * 0.25;
            json!({"joints":[0,1,0,0],"weights":[w,1.0-w,0,0]})
        })
        .collect();
    let mut source = json!({
        "id":"sprig","key":"meshes/sprig.mesh","lod_targets":[],
        "geometry":{"vertices":vertices,"indices":[3,1,2],"skin":{
            "influences":influences,
            "rig":{"joints":[{"rest":pose([0,0,0]),"parent":null},{"rest":pose([1,1,0]),"parent":0}],
                   "duration":1,"tracks":[{"joint":1,"keys":[{"time":0,"rotation":[0,0,0,1]},
                    {"time":0.5,"rotation":[0,0,1,0]},{"time":1,"rotation":[0,0,0,-1]}]}]}
        }}
    });
    fs::write(&file, serde_json::to_vec(&source).unwrap()).unwrap();
    let result = convert(&file, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let asset: MeshAsset =
        serde_json::from_slice(&fs::read(output.join("mesh.json")).unwrap()).unwrap();
    let layout = asset.skin.unwrap();
    assert_eq!(layout.joint_count, 2);
    assert!(layout.palette_translation_bound >= 2.0 * 2.0_f64.sqrt());
    assert_eq!(asset.geometry_bytes(0), Some(3 * 56 + 3 * 4));
    assert_eq!(asset.byte_len(), Some(3 * 56 + 3 * 4 + layout.rig_bytes));
    let loose = Vfs::new(vec![Mount::loose(&output.join("payload")).unwrap()]);
    let pack = scratch.path().join("pack");
    publish(&loose, &pack).unwrap();
    let packed = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let bytes = packed
        .read_range(&asset.key, asset.range(0).unwrap())
        .unwrap();
    let decoded = asset.decode_lod(0, &bytes).unwrap();
    let skin = decoded.skin.unwrap();
    assert_eq!(decoded.vertices.len(), 3);
    for (vertex, influence) in decoded.vertices.iter().zip(skin.influences) {
        let source_index = positions
            .iter()
            .position(|p| p.map(|v| v as f32) == vertex.position)
            .unwrap();
        assert_ne!(source_index, 0);
        assert_eq!(influence.weights[0], source_index as f32 * 0.25);
    }
    for (offset, byte) in [(38, 255), (47, 255), (168, 255), (180, b'!')] {
        let mut broken = bytes.clone();
        broken[offset] = byte;
        assert!(asset.decode_lod(0, &broken).is_err(), "offset {offset}");
    }
    assert!(asset.decode_lod(0, &bytes[..bytes.len() - 1]).is_err());
    let mut wrong = asset.clone();
    wrong.skin.as_mut().unwrap().joint_count = 3;
    assert!(wrong.decode_lod(0, &bytes).is_err());
    wrong = asset.clone();
    wrong.skin.as_mut().unwrap().palette_translation_bound = 0.0;
    assert!(wrong.validate().is_ok());
    assert!(wrong.decode_lod(0, &bytes).is_err());
    wrong = asset.clone();
    wrong.bounds.min[2] = 0.0;
    assert!(wrong.decode_lod(0, &bytes).is_err());
    wrong.skin.as_mut().unwrap().rig_bytes = u64::MAX;
    assert!(wrong.validate().is_err());
    source["lod_targets"] = json!([{"triangles":1,"error":1}]);
    fs::write(&file, serde_json::to_vec(&source).unwrap()).unwrap();
    let result = convert(&file, &scratch.path().join("invalid"));
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("automatic skinned LOD"));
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

#[test]
fn mirrored_uv_frames_split_vertices_and_survive_the_cooked_layout() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("mirror.json");
    let out = dir.path().join("mesh");
    let vertices = [
        ([0., 0., 0.], [0., 0.]),
        ([1., 0., 0.], [1., 0.]),
        ([0., 1., 0.], [0., 1.]),
        ([-1., 0., 0.], [1., 0.]),
    ]
    .map(|(position, uv)| json!({"position":position,"uv":uv,"normal":[0,0,1]}));
    let source = json!({
        "id":"mirror","key":"mirror.mesh","tangents":true,
        "geometry":{"vertices":vertices,"indices":[0,1,2,0,2,3]}
    });
    fs::write(&input, serde_json::to_vec(&source).unwrap()).unwrap();
    mundus_cook::mesh::convert_mesh(&input, &out).unwrap();
    let mesh: MeshAsset =
        serde_json::from_slice(&fs::read(out.join("mesh.json")).unwrap()).unwrap();
    assert!(mesh.tangents);
    assert_eq!(mesh.vertex_stride(), 48);
    assert_eq!(mesh.lods[0].vertices, 6);
    let mut bytes = fs::read(out.join("payload/mirror.mesh")).unwrap();
    let geometry = mesh.decode_lod(0, &bytes).unwrap();
    let signs: HashSet<_> = geometry.tangents.iter().map(|t| t[3] as i8).collect();
    assert_eq!(signs, HashSet::from([-1, 1]));
    assert_eq!(geometry.tangents.len(), geometry.vertices.len());
    bytes[44..48].copy_from_slice(&0f32.to_le_bytes());
    assert!(mesh.decode_lod(0, &bytes).is_err());
}
