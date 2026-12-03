use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    Bounds, PlacementMarker, PlacementPages, Pose, Space, SpaceScene, SpawnPoint, Terrain,
    TerrainBrush, TerrainEdit, TerrainLayout, TerrainLod, TerrainPage, TerrainSample, TerrainTile,
    TerrainVertex, TextureLayout, USER_LAYER_FORMAT_VERSION, USER_LAYER_KEY, WORLD_FORMAT_VERSION,
    WORLD_INDEX_KEY, WorldEditor, WorldIndex, WorldRepresentation,
};

#[path = "../../mundus-world/examples/support/portal_lab.rs"]
mod portal_lab_records;
use portal_lab_records::project_portal_lab;

#[test]
fn cooks_identical_packed_and_loose_snapshots() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    copy_fixture(&source);
    let pack = scratch.path().join("pack");
    let loose = scratch.path().join("loose");
    assert!(cook(&source, &pack, None).status.success());

    let result = cook_loose(&source, &loose, None);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let packed = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let cooked_loose = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
    assert!(
        packed
            .keys()
            .unwrap()
            .iter()
            .any(|key| key.starts_with("terrain/"))
    );
    assert_snapshot_eq(&packed, &cooked_loose);

    assert!(!cook_loose(&source, &loose, None).status.success());
    let failed = scratch.path().join("failed");
    fs::write(source.join(WORLD_INDEX_KEY), b"bad input").unwrap();
    assert!(!cook_loose(&source, &failed, None).status.success());
    assert!(!failed.exists());
}

#[test]
fn authored_sun_undo_and_redo_round_trip_through_packed_and_loose_cook() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    let base = copy_fixture(&source);
    let user = scratch.path().join("user");
    let pack = scratch.path().join("pack");
    let loose = scratch.path().join("loose");
    let edit_file = user.join(USER_LAYER_KEY);
    let quality_file = user.join("settings/lighting-quality.json");
    let quality = br#"{"version":1,"base":"balanced"}"#;
    fs::create_dir_all(edit_file.parent().unwrap()).unwrap();
    fs::create_dir_all(quality_file.parent().unwrap()).unwrap();
    fs::write(&quality_file, quality).unwrap();

    let mut editor = open_editor(&base);
    let space = "courtyard";
    let scene_key = editor.index().space(space).unwrap().scene.clone();
    let original = editor.scene(space).unwrap().sun.unwrap();
    assert!(
        !editor
            .set_sun(space, original.direction, original.illuminance)
            .unwrap()
    );
    assert!(
        editor
            .set_sun(space, [0.0; 3], original.illuminance)
            .is_err()
    );
    assert!(
        editor
            .set_sun(space, original.direction, f32::INFINITY)
            .is_err()
    );
    let edited = mundus_world::Sun {
        direction: [0.2, -0.9, -0.35],
        illuminance: 73_000.0,
        ..original
    };
    assert!(
        editor
            .set_sun(space, edited.direction, edited.illuminance)
            .unwrap()
    );
    assert_eq!(editor.scene(space).unwrap().sun, Some(edited));
    let stale = editor.begin_scene_load(space).unwrap();
    editor.evict_scene(space);
    assert!(editor.undo());
    assert!(!editor.install_scene(stale.load(|key| base.read(key)).unwrap()));
    let restored = editor
        .begin_scene_load(space)
        .unwrap()
        .load(|key| base.read(key))
        .unwrap();
    assert!(editor.install_scene(restored));
    assert_eq!(editor.scene(space).unwrap().sun, Some(original));

    #[derive(serde::Deserialize)]
    struct SavedLayer {
        version: u32,
        suns: Vec<SavedSun>,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SavedSun {
        space: String,
        direction: [f32; 3],
        illuminance: f32,
    }

    let save = |editor: &WorldEditor| {
        editor
            .write_user_layer(fs::File::create(&edit_file).unwrap())
            .unwrap();
        serde_json::from_slice::<SavedLayer>(&fs::read(&edit_file).unwrap()).unwrap()
    };
    let undone = save(&editor);
    assert_eq!(undone.version, USER_LAYER_FORMAT_VERSION);
    assert!(undone.suns.is_empty());
    successful_stdout(cook(&source, &pack, Some(&user)));
    let baseline = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let sun = |vfs: &Vfs| {
        SpaceScene::from_bytes(&vfs.read(&scene_key).unwrap())
            .unwrap()
            .sun
    };
    assert_eq!(sun(&baseline), Some(original));

    assert!(editor.redo());
    let saved = save(&editor);
    assert_eq!(saved.version, USER_LAYER_FORMAT_VERSION);
    let [saved_sun] = saved.suns.as_slice() else {
        panic!("expected one authored sun override");
    };
    assert_eq!(saved_sun.space, space);
    assert_eq!(
        saved_sun.direction.map(f32::to_bits),
        edited.direction.map(f32::to_bits)
    );
    assert_eq!(
        saved_sun.illuminance.to_bits(),
        edited.illuminance.to_bits()
    );
    let user_mount = Vfs::new(vec![
        Mount::loose(&source).unwrap(),
        Mount::loose(&user).unwrap(),
    ]);
    let reopened = open_editor(&user_mount);
    assert_eq!(reopened.scene(space).unwrap().sun, Some(edited));

    assert_products(cook(&source, &pack, Some(&user)), 1, 1);
    let packed = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    successful_stdout(cook_loose(&source, &loose, Some(&user)));
    let loose = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
    assert_snapshot_eq(&packed, &loose);
    assert_eq!(sun(&packed), Some(edited));
    assert_eq!(sun(&baseline), Some(original));
    let changed = packed
        .keys()
        .unwrap()
        .into_iter()
        .filter(|key| packed.read(key).unwrap() != baseline.read(key).unwrap())
        .collect::<Vec<_>>();
    let mut expected = [
        scene_key,
        PlacementPages::index_key("portal-lab", "courtyard"),
        format!(
            "{}/environment.json",
            PlacementPages::directory_key("portal-lab", "courtyard")
        ),
    ];
    expected.sort_unstable();
    assert_eq!(changed, expected);
    assert_eq!(fs::read(quality_file).unwrap(), quality);
    assert_eq!(
        packed
            .read("settings/lighting-quality.json")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
}

fn assert_snapshot_eq(packed: &Vfs, loose: &Vfs) {
    let keys = packed.keys().unwrap();
    assert_eq!(keys, loose.keys().unwrap());
    for key in &keys {
        assert_eq!(packed.read(key).unwrap(), loose.read(key).unwrap(), "{key}");
    }
}
fn cook_loose(source: &Path, destination: &Path, layers: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mundus-cook"));
    command.arg("--loose").arg(source).arg(destination);
    if let Some(layers) = layers {
        command.arg(layers);
    }
    command.output().unwrap()
}

#[test]
fn overview_tiles_match_in_packed_and_loose_snapshots_and_rebuild_by_sample_dependency() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    let pack = scratch.path().join("pack");
    let loose = scratch.path().join("loose");
    let layer = scratch.path().join("layer");
    let (layout, terrain) = write_overview_source(&source);

    let tile = |level, x, z| TerrainTile {
        level,
        coord: [x, z],
    };
    let tiles = [
        tile(1, 0, 0),
        tile(1, 1, 0),
        tile(1, 2, 0),
        tile(1, 0, 1),
        tile(1, 1, 1),
        tile(1, 2, 1),
        tile(2, 0, 0),
        tile(2, 1, 0),
        tile(3, 0, 0),
    ];
    let first = successful_stdout(cook(&source, &pack, None));
    let packed = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let mut expected_keys = tiles.map(|tile| TerrainLayout::tile_key("overview", tile));
    expected_keys.sort();
    let actual_keys: Vec<_> = packed
        .keys()
        .unwrap()
        .into_iter()
        .filter(|key| key.starts_with("terrain/overview/overview/"))
        .collect();
    assert_eq!(actual_keys, expected_keys);
    assert!(
        first.contains("Terrain tile products built=9 reused=0."),
        "{first}"
    );
    successful_stdout(cook_loose(&source, &loose, None));
    let cooked_loose = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
    assert_snapshot_eq(&packed, &cooked_loose);
    for tile in tiles {
        let key = TerrainLayout::tile_key("overview", tile);
        let payload = packed.read(&key).unwrap();
        assert_eq!(payload.len() as u64, layout.tile_byte_len(tile).unwrap());
        assert_eq!(
            layout.decode_tile(tile, 0, &payload).unwrap(),
            layout.build_tile(&terrain, tile, 0).unwrap()
        );
    }

    let warm = successful_stdout(cook(&source, &pack, None));
    assert!(
        warm.contains("Terrain tile products built=0 reused=9."),
        "{warm}"
    );
    assert!(warm.contains("written_entries: 0"), "{warm}");

    // At the clipped corner, material is retained at every level. The height
    // change is outside the first level-1 tile but changes its edge normal.
    let mut edited = terrain.clone();
    let clipped_corner = [82, 34];
    let halo = [33, 0];
    edited.samples[(clipped_corner[1] * 83 + clipped_corner[0]) as usize].material = 7;
    edited.samples[(halo[1] * 83 + halo[0]) as usize].height += 1.5;
    let changes = [clipped_corner, halo].map(|coordinate| {
        serde_json::json!({
            "space": "overview",
            "coordinate": coordinate,
            "sample": edited.sample(coordinate).unwrap(),
        })
    });
    write_json(
        &layer,
        USER_LAYER_KEY,
        &serde_json::json!({
            "version": USER_LAYER_FORMAT_VERSION,
            "world": "overview",
            "portals": [],
            "placements": [],
            "terrain_samples": changes,
            "suns": [],
        }),
    );
    let incremental = successful_stdout(cook(&source, &pack, Some(&layer)));
    assert!(
        incremental.contains("Terrain tile products built=6 reused=3."),
        "{incremental}"
    );
    let revised = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    for tile_address in tiles {
        let key = TerrainLayout::tile_key("overview", tile_address);
        let before = packed.read(&key).unwrap();
        let after = revised.read(&key).unwrap();
        let changed = [
            tile(1, 0, 0),
            tile(1, 1, 0),
            tile(1, 2, 1),
            tile(2, 0, 0),
            tile(2, 1, 0),
            tile(3, 0, 0),
        ]
        .contains(&tile_address);
        assert_eq!(before != after, changed, "{key}");
        assert_eq!(
            after,
            layout
                .build_tile(&edited, tile_address, 0)
                .unwrap()
                .encode(),
            "{key}"
        );
    }
    let edited_loose = scratch.path().join("edited-loose");
    successful_stdout(cook_loose(&source, &edited_loose, Some(&layer)));
    let edited_loose = Vfs::new(vec![Mount::loose(&edited_loose).unwrap()]);
    assert_snapshot_eq(&revised, &edited_loose);
}

#[test]
fn sun_horizon_batch_matches_single_pages_and_publishes_atomically() {
    use mundus_world::sun_horizon::SunHorizon;
    let temp = tempfile::tempdir().unwrap();
    let dest = |name: &str| temp.path().join(name);
    let source = dest("source");
    write_overview_source(&source);
    let scene_key = "world/portal-lab/overview.json";
    let mut scene = SpaceScene::from_bytes(&fs::read(source.join(scene_key)).unwrap()).unwrap();
    scene.sun = Some(mundus_world::Sun {
        direction: [0.5, -1., 0.2],
        color: [1.; 3],
        illuminance: 1000.,
        shadows: true,
        shadow_distance: 100.,
    });
    write_json(&source, scene_key, &scene);
    let run = || Command::new(env!("CARGO_BIN_EXE_mundus-cook"));
    let pack = dest("source-pack");
    successful_stdout(
        run()
            .arg("--placement-pages")
            .arg(&source)
            .arg(&pack)
            .output()
            .unwrap(),
    );
    let coords = dest("pages.json");
    let batch = |output: &Path| {
        run()
            .arg("sun-horizon-batch")
            .arg(output)
            .arg("overview")
            .arg(&coords)
            .args(["2", "64"])
            .arg(&pack)
            .output()
            .unwrap()
    };
    fs::write(&coords, "[[1,0],[0,0],[1,0]]").unwrap();
    let overlay = dest("batch");
    successful_stdout(batch(&overlay));
    let result = Vfs::new(vec![Mount::packed(&overlay).unwrap()]);
    assert_eq!(result.keys().unwrap().len(), 2);
    for x in [0, 1] {
        let single = dest(&format!("single-{x}"));
        successful_stdout(
            run()
                .arg("sun-horizon")
                .arg(&single)
                .arg("overview")
                .arg(x.to_string())
                .args(["0", "2", "64"])
                .arg(&pack)
                .output()
                .unwrap(),
        );
        let key = SunHorizon::key("overview", [x, 0]);
        assert_eq!(
            result.read(&key).unwrap(),
            Vfs::new(vec![Mount::packed(&single).unwrap()])
                .read(&key)
                .unwrap()
        );
    }
    let bad = dest("bad");
    fs::write(&coords, "[[0,0],[999,999]]").unwrap();
    assert!(!batch(&bad).status.success());
    assert!(!bad.exists());
}

fn write_overview_source(source: &Path) -> (TerrainLayout, Terrain) {
    let [width, depth] = [83, 35];
    let terrain = Terrain {
        origin: [0.0; 2],
        spacing: 1.0,
        dimensions: [width, depth],
        samples: (0..depth)
            .flat_map(|z| {
                (0..width).map(move |x| TerrainSample {
                    height: (x % 5) as f32 / 4.0 + (z % 7) as f32 / 8.0,
                    material: ((x + z) % 3) as u16,
                })
            })
            .collect(),
    };
    let layout = TerrainLayout::from(&terrain);
    let scene_key = "world/portal-lab/overview.json";
    write_json(
        source,
        WORLD_INDEX_KEY,
        &WorldIndex {
            version: mundus_world::WORLD_INDEX_FORMAT_VERSION,
            record_bases: Vec::new(),
            representation: WorldRepresentation::Authoring,
            id: "overview".into(),
            spawn: SpawnPoint {
                space: "overview".into(),
                pose: Pose::IDENTITY,
            },
            spaces: vec![Space {
                id: "overview".into(),
                scene: scene_key.into(),
                bounds: Bounds {
                    min: [0.0, -4.0, 0.0],
                    max: [(width - 1) as f32, 4.0, (depth - 1) as f32],
                },
            }],
            portals: Vec::new(),
            textures: Vec::new(),
            base_objects: Vec::new(),
            meshes: Vec::new(),
        },
    );
    write_json(
        source,
        scene_key,
        &SpaceScene {
            version: WORLD_FORMAT_VERSION,
            space: "overview".into(),
            placements: Vec::new(),
            terrain: Some(terrain.clone()),
            terrain_pages: None,
            sun: None,
            water_surfaces: Vec::new(),
            grass_patches: Vec::new(),
        },
    );
    (layout, terrain)
}

fn write_json(root: &Path, key: &str, record: &impl serde::Serialize) {
    let path = root.join(key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    serde_json::to_writer(fs::File::create(path).unwrap(), record).unwrap();
}

#[test]
fn boundary_edits_rebuild_only_dependent_pages() {
    let scratch = tempfile::tempdir().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = scratch.path().join("layer");
    let overlay = layer.join(USER_LAYER_KEY);
    fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    let pack = scratch.path().join("pack");
    let first = successful_stdout(cook(&source, &pack, None));
    assert!(
        first.contains("Terrain page products built=12 reused=0."),
        "{first}"
    );
    let original = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let index = read_index(&original);
    let scene_key = &index.space("courtyard").unwrap().scene;
    let scene_bytes = original.read(scene_key).unwrap();
    let cooked = SpaceScene::from_bytes(&scene_bytes).unwrap();
    assert!(
        !serde_json::from_slice::<serde_json::Value>(&scene_bytes)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("terrain")
    );
    let layout = cooked.terrain_pages.unwrap();

    let source = Vfs::new(vec![Mount::loose(&source).unwrap()]);
    let mut editor = open_editor(&source);
    let center = [6.0, 5.0];
    for edit in [
        TerrainEdit::Height { delta: 0.25 },
        TerrainEdit::Paint { material: 4 },
    ] {
        assert!(
            editor
                .apply_terrain_brush(
                    "courtyard",
                    TerrainBrush {
                        center,
                        radius: 0.6,
                        edit,
                    }
                )
                .unwrap()
        );
    }
    editor
        .write_user_layer(fs::File::create(&overlay).unwrap())
        .unwrap();
    let authored = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layered = Vfs::new(vec![
        Mount::loose(&authored).unwrap(),
        Mount::loose(&layer).unwrap(),
    ]);
    let mut reopened = open_editor(&layered);
    assert_eq!(editor.scene("courtyard"), reopened.scene("courtyard"));
    let stdout = successful_stdout(cook(&authored, &pack, Some(&layer)));
    assert!(
        stdout.contains("Scene products built=0 reused=2."),
        "{stdout}"
    );
    assert!(
        stdout.contains("Terrain page products built=4 reused=8."),
        "{stdout}"
    );
    let unchanged = original.keys().unwrap().len() - 4;
    assert!(
        stdout.contains(&format!("reused_entries: {unchanged}, written_entries: 4,")),
        "{stdout}"
    );
    let edited = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    assert_eq!(edited.read(scene_key).unwrap(), scene_bytes);

    let affected = [[1, 0], [1, 1]];
    let mut shared_edges = Vec::new();
    for coord in layout.pages() {
        for lod in [TerrainLod::Coarse, TerrainLod::Fine] {
            let key = TerrainLayout::key("courtyard", coord, lod);
            let previous = original.read(&key).unwrap();
            let bytes = edited.read(&key).unwrap();
            if !affected.contains(&coord) {
                assert_eq!(previous, bytes, "{key}");
                continue;
            }
            assert_ne!(previous, bytes, "{key}");
            let edge = shared_edge(&layout.decode_page(coord, lod, &bytes).unwrap(), center[1]);
            let old_edge = shared_edge(
                &layout.decode_page(coord, lod, &previous).unwrap(),
                center[1],
            );
            let vertex =
                |edge: &[TerrainVertex]| *edge.iter().find(|v| v.position[0] == center[0]).unwrap();
            assert_eq!(vertex(&edge).material, 4);
            assert!(vertex(&edge).position[1] > vertex(&old_edge).position[1]);
            shared_edges.push(edge);
        }
    }
    assert!(shared_edges.iter().all(|edge| edge == &shared_edges[0]));

    // The edited sample lies only in the north page. The boundary normal of
    // the south page still depends on that outside height.
    assert!(
        reopened
            .apply_terrain_brush(
                "courtyard",
                TerrainBrush {
                    center: [center[0], center[1] - layout.spacing],
                    radius: layout.spacing * 0.5,
                    edit: TerrainEdit::Height { delta: 0.1 },
                }
            )
            .unwrap()
    );
    reopened
        .write_user_layer(fs::File::create(&overlay).unwrap())
        .unwrap();
    let stdout = successful_stdout(cook(&authored, &pack, Some(&layer)));
    assert!(
        stdout.contains("Terrain page products built=4 reused=8."),
        "{stdout}"
    );
    let halo_edit = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let loose = scratch.path().join("edited-loose");
    successful_stdout(cook_loose(&authored, &loose, Some(&layer)));
    assert_snapshot_eq(&halo_edit, &Vfs::new(vec![Mount::loose(&loose).unwrap()]));
    for lod in [TerrainLod::Coarse, TerrainLod::Fine] {
        let [north, south] = affected.map(|coord| {
            let page = read_page(&halo_edit, &layout, coord, lod);
            shared_edge(&page, center[1])
        });
        assert_eq!(north, south);
        let before = shared_edges[0]
            .iter()
            .find(|v| v.position[0] == center[0])
            .unwrap();
        let after = south.iter().find(|v| v.position[0] == center[0]).unwrap();
        assert_eq!(before.position, after.position);
        assert_eq!(before.material, after.material);
        assert_ne!(before.normal, after.normal);
    }

    let catalog = fs::read(pack.join("active.idx")).unwrap();
    let stdout = successful_stdout(cook(&authored, &pack, Some(&layer)));
    assert!(
        stdout.contains("Terrain page products built=0 reused=12."),
        "{stdout}"
    );
    assert!(
        stdout.contains("written_entries: 0, written_bytes: 0,"),
        "{stdout}"
    );
    assert_eq!(fs::read(pack.join("active.idx")).unwrap(), catalog);
}

fn shared_edge(page: &TerrainPage, z: f32) -> Vec<TerrainVertex> {
    let mut edge: Vec<_> = page
        .vertices
        .iter()
        .copied()
        .filter(|v| v.position[2] == z)
        .collect();
    edge.sort_by(|a, b| a.position[0].total_cmp(&b.position[0]));
    assert_eq!(edge.len(), 17);
    edge
}

fn read_page(vfs: &Vfs, layout: &TerrainLayout, coord: [u32; 2], lod: TerrainLod) -> TerrainPage {
    let key = TerrainLayout::key("courtyard", coord, lod);
    layout
        .decode_page(coord, lod, &vfs.read(&key).unwrap())
        .unwrap()
}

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
        .map(Result::unwrap)
        .find(|entry| {
            let bytes = fs::read(entry.path()).unwrap();
            SpaceScene::from_bytes(&bytes[32..]).is_ok()
        })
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
    let mut editor = open_editor(&authoring);
    let mut edited_portal = original.portals[0].clone();
    std::mem::swap(&mut edited_portal.a, &mut edited_portal.b);
    edited_portal.a.pose.translation[0] += 0.0625;
    edited_portal.half_size = new_size;
    assert!(
        editor
            .set_portal(
                portal_id,
                edited_portal.a.clone(),
                edited_portal.b.clone(),
                new_size
            )
            .unwrap()
    );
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
    let reopened = open_editor(&authoring);
    assert_eq!(reopened.index().portals[0], edited_portal);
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
    assert_eq!(new_index.portals[0], edited_portal);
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
    assert_eq!(old_scene.terrain_pages, new_scene.terrain_pages);
    let layout = new_scene.terrain_pages.unwrap();
    let coord = [1, 0];
    let before_page = read_page(&old, &layout, coord, TerrainLod::Fine);
    let after_page = read_page(&new, &layout, coord, TerrainLod::Fine);
    let before = layout
        .fine_surface_at(coord, &before_page, [6.0, 5.0])
        .unwrap();
    let after = layout
        .fine_surface_at(coord, &after_page, [6.0, 5.0])
        .unwrap();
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
    // Exercise the inline v9 path. The native path checks resources earlier.
    let authoring = copy_fixture_matching(&source, |key| !key.starts_with("records/"));
    let index_path = source.join(WORLD_INDEX_KEY);
    let mut index = Arc::unwrap_or_clone(
        project_portal_lab(&Arc::new(read_index(&authoring)), &authoring).unwrap(),
    );
    fs::write(&index_path, serde_json::to_vec(&index).unwrap()).unwrap();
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
            error.contains(&key)
                && (error.contains("payload bytes") || error.contains("mesh payload")),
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
    copy_fixture_matching(destination, |_| true)
}

fn open_editor(vfs: &Vfs) -> WorldEditor {
    WorldEditor::open_with_projection(|key| vfs.read(key), |world| project_portal_lab(world, vfs))
        .unwrap()
}

fn copy_fixture_matching(destination: &Path, include: impl Fn(&str) -> bool) -> Vfs {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let authoring = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
    for key in authoring
        .keys()
        .unwrap()
        .into_iter()
        .filter(|key| include(key))
    {
        let path = destination.join(&key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, authoring.read(&key).unwrap()).unwrap();
    }
    authoring
}

fn assert_texture_payloads(index: &WorldIndex, loose: &Vfs, packed: &Vfs) {
    assert_eq!(index.textures.len(), 2);
    for texture in &index.textures {
        let layout = texture.layout().unwrap();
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

fn successful_stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).unwrap()
}

fn assert_products(output: Output, built: usize, reused: usize) {
    let output = successful_stdout(output);
    let expected = format!("Scene products built={built} reused={reused}.");
    assert!(output.contains(&expected), "{output}");
}

fn read_index(vfs: &Vfs) -> WorldIndex {
    WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap()
}

fn read_scene(vfs: &Vfs, key: &str) -> SpaceScene {
    SpaceScene::from_bytes(&vfs.read(key).unwrap()).unwrap()
}
