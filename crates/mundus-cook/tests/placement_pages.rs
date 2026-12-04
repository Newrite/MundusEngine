use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use mundus_cook::hlod::{forest_packets, forest_tiers};
use mundus_cook::source_provenance::{self, AuthoringProvenance};
use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::placement_overrides::{self, PlacementOverride};
use mundus_world::{
    Bounds, NativeWorld, PackedPlacementSource, PackedPlacementStartup, PlacementPages,
    PlacementResolveBudget, SpaceScene, USER_LAYER_KEY, WORLD_INDEX_KEY, WorldEditor, WorldIndex,
};

#[path = "../../mundus-world/examples/support/portal_lab.rs"]
mod portal_lab_records;
use portal_lab_records::portal_lab_catalog;

#[test]
fn ordinary_editor_baseline_records_consumed_raw_world_scene_and_assets() {
    let source = fixture();
    let scratch = tempfile::tempdir().unwrap();
    let pack = scratch.path().join("pack");
    let flags = ["--placement-pages", "--authoring-provenance"];
    cook(&source, &pack, &flags, None);
    let raw = Vfs::new(vec![Mount::loose(&source).unwrap()]);
    let baseline = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let cook_world = world(&baseline);
    let mut editor = WorldEditor::open_with_catalog(
        |key| raw.read(key),
        |world| portal_lab_catalog(world, &raw),
    )
    .unwrap();
    let snapshot = editor.placement_source("courtyard", 0).unwrap().unwrap();
    let scene = &cook_world.space("courtyard").unwrap().scene;
    let provenance_bytes = baseline.resource_len(source_provenance::KEY).unwrap();
    assert!(AuthoringProvenance::read(&baseline, provenance_bytes - 1).is_err());
    let proof = AuthoringProvenance::read(&baseline, provenance_bytes).unwrap();
    assert_eq!(proof.record(WORLD_INDEX_KEY), Some(snapshot.world));
    assert_eq!(proof.record(scene), Some(snapshot.scene));
    assert_ne!(
        proof.record(WORLD_INDEX_KEY),
        Some(
            baseline
                .resource_fingerprint(WORLD_INDEX_KEY, 0)
                .unwrap()
                .fingerprint
        )
    );
    let assets: Vec<_> = proof.assets().collect();
    assert!(!assets.is_empty());
    assert_eq!(
        assets.len(),
        cook_world.meshes.len() + cook_world.textures.len()
    );
    for (key, stamp) in assets {
        assert_eq!(
            raw.resource_fingerprint(key, stamp.len)
                .unwrap()
                .fingerprint,
            stamp
        );
    }
    assert!(cook(&source, &pack, &flags, None).contains("written_entries: 0"));

    let source =
        PackedPlacementSource::load_prepared(&baseline, 1 << 20, cook_world.clone()).unwrap();
    let budget = PlacementResolveBudget {
        source_bytes: 1 << 20,
        metadata_bytes: 1 << 20,
        staged_bytes: 1 << 20,
        published_bytes: 1 << 20,
        max_placements: 512,
        max_override_ids: 2,
    };
    let private = scratch.path().join("effective");
    let initial = source
        .resolve("courtyard", &baseline, &private, budget, || true)
        .unwrap();
    assert!(initial.reads.canonical_scene_bytes > 0);
    let id = "sculpture-west";
    let placement = editor
        .scene("courtyard")
        .unwrap()
        .placements
        .iter()
        .find(|placement| placement.id == id)
        .unwrap()
        .clone();
    let mut pose = placement.pose;
    pose.translation[0] = 0.25;
    assert!(editor.set_placement_pose("courtyard", id, pose).unwrap());
    let mut snapshot = editor.placement_source("courtyard", 1).unwrap().unwrap();
    let loose = scratch.path().join("overrides");
    let key = placement_overrides::key(&cook_world.id, "courtyard", id).unwrap();
    let path = loose.join(&key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let edited = snapshot.moves.pop().unwrap();
    assert_eq!(edited.pose, pose);
    fs::write(
        path,
        PlacementOverride::Put { placement: edited }
            .into_bytes(&cook_world.id, "courtyard", id)
            .unwrap(),
    )
    .unwrap();
    let overlay = scratch.path().join("override-pack");
    publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &overlay).unwrap();
    let overlay = Vfs::new(vec![Mount::packed(&overlay).unwrap()]);
    let moved = source
        .resolve("courtyard", &overlay, &private, budget, || true)
        .unwrap();
    assert_ne!(moved.authority, initial.authority);
    assert_eq!(moved.reads.canonical_scene_bytes, 0);
    assert!(moved.reads.override_bytes > 0);
    let matches: Vec<_> = moved
        .pages
        .pages()
        .iter()
        .flat_map(|page| {
            moved
                .pages
                .read_page(page.id)
                .unwrap()
                .into_iter()
                .filter_map(|row| (row.id == id).then_some((page.id.cell, row.pose)))
        })
        .collect();
    assert_eq!(matches, [([0, 0], pose)]);
    assert!(editor.undo());
    assert!(
        editor
            .placement_source("courtyard", 0)
            .unwrap()
            .unwrap()
            .moves
            .is_empty()
    );
    let restored = source
        .resolve("courtyard", &baseline, &private, budget, || true)
        .unwrap();
    assert_eq!(restored.reads.canonical_scene_bytes, 0);
    assert_eq!(restored.reads.override_bytes, 0);
    for descriptor in initial.pages.pages() {
        assert_eq!(
            initial
                .pages
                .page_fingerprint(descriptor.id, 0)
                .unwrap()
                .fingerprint,
            restored
                .pages
                .page_fingerprint(descriptor.id, 0)
                .unwrap()
                .fingerprint,
        );
    }
}

#[test]
fn empty_world_placement_pages_are_opt_in_for_both_mounts() {
    const POLICY: &[u8] =
        include_bytes!("../../../data/coastal-packed-placements/settings/packed-placements.json");
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/alpha-lab");
    stage_fixture(&Vfs::new(vec![Mount::loose(&fixture).unwrap()]), &source);
    let header = source.join(WORLD_INDEX_KEY);
    let mut world = WorldIndex::from_bytes(&fs::read(&header).unwrap()).unwrap();
    world.record_bases.clear();
    fs::write(&header, serde_json::to_vec(&world).unwrap()).unwrap();
    for space in &world.spaces {
        let path = source.join(&space.scene);
        let mut scene = SpaceScene::from_bytes(&fs::read(&path).unwrap()).unwrap();
        scene.placements.clear();
        fs::write(path, serde_json::to_vec(&scene).unwrap()).unwrap();
    }
    let policy = source.join(PackedPlacementStartup::KEY);
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    fs::write(policy, POLICY).unwrap();
    let pack = scratch.path().join("pack");
    let loose = scratch.path().join("loose");
    cook(&source, &pack, &[], None);
    let ordinary = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let original_keys = ordinary.keys().unwrap();
    assert!(
        !original_keys
            .iter()
            .any(|key| key.starts_with("placement-pages/"))
    );
    assert!(
        !original_keys
            .iter()
            .any(|key| key == PackedPlacementStartup::KEY)
    );

    cook(&source, &pack, &["--placement-pages"], None);
    cook(&source, &loose, &["--loose", "--placement-pages"], None);
    let packed = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let loose = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
    let keys = packed.keys().unwrap();
    assert_eq!(keys, loose.keys().unwrap());
    assert!(keys.iter().any(|key| key.starts_with("placement-pages/")));
    assert_eq!(PackedPlacementStartup::read_bytes(&packed).unwrap(), POLICY);
    for key in &keys {
        assert_eq!(packed.read(key).unwrap(), loose.read(key).unwrap(), "{key}");
    }
    for key in &original_keys {
        assert_eq!(
            ordinary.read(key).unwrap(),
            packed.read(key).unwrap(),
            "{key}"
        );
    }
    assert!(cook(&source, &pack, &["--placement-pages"], None).contains("written_entries: 0"));
    cook(&source, &pack, &[], None);
    assert_eq!(
        Vfs::new(vec![Mount::packed(&pack).unwrap()])
            .keys()
            .unwrap(),
        original_keys
    );
    // The existing mount is still a readable snapshot after republishing.
    assert!(
        packed
            .read(
                keys.iter()
                    .find(|key| key.starts_with("placement-pages/"))
                    .unwrap()
            )
            .is_ok()
    );
}

#[test]
fn forest_world_cook_retains_the_published_pack_when_geometry_fails() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    stage_fixture(&Vfs::new(vec![Mount::loose(&fixture()).unwrap()]), &source);
    let pack = scratch.path().join("pack");
    cook(&source, &pack, &["--placement-pages"], None);
    let published = pack.join("active.idx");
    let catalog = fs::read(&published).unwrap();
    let records: [(&str, &[u8]); 4] = [
        (
            forest_packets::POLICY_KEY,
            include_bytes!("../../../data/coastal-forest/settings/forest-node-packets.json"),
        ),
        (
            forest_tiers::POLICY_KEY,
            include_bytes!("../../../data/coastal-forest/settings/forest-tiers.json"),
        ),
        (
            "settings/forest-spatial-bands.json",
            include_bytes!("../../../data/coastal-forest-tiers/settings/forest-spatial-bands.json"),
        ),
        (
            "settings/forest-far-lods.json",
            include_bytes!("../../../data/coastal-forest-lods/settings/forest-far-lods.json"),
        ),
    ];
    fs::create_dir_all(source.join("settings")).unwrap();
    for (key, bytes) in records {
        fs::write(source.join(key), bytes).unwrap();
    }

    let result = Command::new(env!("CARGO_BIN_EXE_mundus-cook"))
        .arg("--placement-pages")
        .arg(&source)
        .arg(&pack)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success(), "{stderr}");
    assert!(
        stderr.contains("forest LOD recipe requires the exact cooked world"),
        "{stderr}"
    );
    assert_eq!(fs::read(&published).unwrap(), catalog);
}

#[test]
fn a_sparse_edit_crosses_cells_and_pages_load_without_scene_payload() {
    let fixture = fixture();
    let source = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
    let scratch = tempfile::tempdir().unwrap();
    let pack = scratch.path().join("pack");
    let loose_root = scratch.path().join("loose");
    let layer = scratch.path().join("layer");
    let layer_path = layer.join(USER_LAYER_KEY);
    fs::create_dir_all(layer_path.parent().unwrap()).unwrap();
    let mut editor = WorldEditor::open_with_catalog(
        |key| source.read(key),
        |world| portal_lab_catalog(world, &source),
    )
    .unwrap();
    let authored = editor
        .scene("courtyard")
        .unwrap()
        .placements
        .iter()
        .find(|row| row.id == "sculpture-west")
        .unwrap()
        .clone();
    let mut edited = authored.clone();
    assert!(authored.pose.translation[0] < 0.0);
    edited.pose.translation[0] = 0.25;
    assert!(
        editor
            .set_placement_pose("courtyard", &edited.id, edited.pose)
            .unwrap()
    );
    editor
        .write_user_layer(fs::File::create(layer_path).unwrap())
        .unwrap();
    cook(&fixture, &pack, &["--placement-pages"], Some(&layer));
    cook(
        &fixture,
        &loose_root,
        &["--placement-pages", "--loose"],
        Some(&layer),
    );
    let packed = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let loose = Vfs::new(vec![Mount::loose(&loose_root).unwrap()]);
    let world = world(&packed);
    let scene_key = &world.space("courtyard").unwrap().scene;
    let mut scene = SpaceScene::from_bytes(&packed.read(scene_key).unwrap()).unwrap();
    let mut expected = std::mem::take(&mut scene.placements);
    expected.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    fs::remove_file(loose_root.join(scene_key)).unwrap();
    assert!(loose.read(scene_key).is_err());

    for vfs in [&packed, &loose] {
        let pages = PlacementPages::read(vfs, world.clone(), "courtyard").unwrap();
        assert_eq!(pages.read_metadata().unwrap(), scene);
        assert_eq!(pages.terrain_layout(), scene.terrain_pages.as_ref());
        assert_eq!(pages.sun(), scene.sun);
        assert_eq!(pages.placement_count() as usize, expected.len());
        let mut actual = Vec::new();
        for page in pages.pages() {
            let rows = pages.read_page(page.id).unwrap();
            if let Some(row) = rows.iter().find(|row| row.id == edited.id) {
                assert_eq!(page.id.cell, [0, 0]);
                assert_eq!(row, &edited);
            }
            actual.extend(rows);
        }
        actual.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(actual, expected);
        assert!(actual.contains(&edited));

        // The floor has its origin in the x=0 cell and extends into the negative-x cell.
        let floor = Bounds {
            min: [-1.0, -0.3, 5.0],
            max: [-0.5, -0.1, 6.0],
        };
        assert!(pages.overlapping(floor).any(|page| page.id.cell == [0, 0]));
        let outside = Bounds {
            min: [50.0; 3],
            max: [60.0; 3],
        };
        assert_eq!(pages.overlapping(outside).count(), 0);
    }
}

#[test]
fn placement_reads_do_not_require_the_environment_payload() {
    let scratch = tempfile::tempdir().unwrap();
    let loose = scratch.path().join("loose");
    cook(&fixture(), &loose, &["--loose", "--placement-pages"], None);
    let vfs = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
    let world = world(&vfs);
    let index_key = PlacementPages::index_key(&world.id, "courtyard");
    let environment_key = index_key.replace("index.json", "environment.json");
    let index: serde_json::Value = serde_json::from_slice(&vfs.read(&index_key).unwrap()).unwrap();
    assert_eq!(index["scene"]["grass_patches"], serde_json::json!([]));
    assert_eq!(index["scene"]["water_surfaces"], serde_json::json!([]));
    assert!(vfs.read(&environment_key).is_ok());
    fs::remove_file(loose.join(&environment_key)).unwrap();

    let pages = PlacementPages::read(&vfs, world, "courtyard").unwrap();
    assert!(!pages.read_page(pages.pages()[0].id).unwrap().is_empty());
    assert!(pages.terrain_layout().is_some());
    assert!(
        pages
            .read_metadata()
            .unwrap_err()
            .to_string()
            .contains(&environment_key)
    );
}

#[test]
fn rejects_mismatched_index_and_page_payloads() {
    let scratch = tempfile::tempdir().unwrap();
    let loose = scratch.path().join("loose");
    cook(&fixture(), &loose, &["--loose", "--placement-pages"], None);
    let vfs = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
    let world = world(&vfs);
    let index_path = loose.join(PlacementPages::index_key(&world.id, "courtyard"));
    let original_index = fs::read(&index_path).unwrap();
    let pages = PlacementPages::read(&vfs, world.clone(), "courtyard").unwrap();
    let id = pages.pages()[0].id;
    let path = loose.join(pages.page_key(id));
    let original_payload = fs::read(&path).unwrap();

    let invalid_indices = [
        (
            "version",
            serde_json::json!(0),
            "unsupported placement page index version 0",
        ),
        (
            "world",
            serde_json::json!("other-world"),
            "scope or metadata mismatch",
        ),
        (
            "placement_count",
            serde_json::json!(0),
            "total does not match",
        ),
    ];
    for (field, value, message) in invalid_indices {
        let mut index: serde_json::Value = serde_json::from_slice(&original_index).unwrap();
        index[field] = value;
        fs::write(&index_path, serde_json::to_vec(&index).unwrap()).unwrap();
        let error = PlacementPages::read(&vfs, world.clone(), "courtyard")
            .err()
            .unwrap();
        assert!(error.to_string().contains(message), "{error}");
    }
    fs::write(&index_path, &original_index).unwrap();

    fs::write(&path, b"short").unwrap();
    let error = pages.read_page(id).unwrap_err();
    assert!(error.to_string().contains("payload bytes"), "{error}");
    fs::write(&path, vec![b' '; original_payload.len()]).unwrap();
    let error = pages.read_page(id).unwrap_err();
    assert!(error.to_string().contains("digest mismatch"), "{error}");

    let mut altered: serde_json::Value = serde_json::from_slice(&original_payload).unwrap();
    altered["placements"][0]["pose"]["translation"][0] = serde_json::json!(10000);
    let altered = serde_json::to_vec(&altered).unwrap();
    fs::write(&path, &altered).unwrap();
    let mut index: serde_json::Value = serde_json::from_slice(&original_index).unwrap();
    index["pages"][0]["payload"]["byte_len"] = serde_json::json!(altered.len());
    index["pages"][0]["payload"]["digest"] =
        serde_json::json!(blake3::hash(&altered).to_hex().as_str());
    fs::write(&index_path, serde_json::to_vec(&index).unwrap()).unwrap();
    let pages = PlacementPages::read(&vfs, world, "courtyard").unwrap();
    let error = pages.read_page(id).unwrap_err();
    assert!(error.to_string().contains("out-of-cell pose"), "{error}");
}

#[test]
fn dense_cells_are_sharded_deterministically_without_truncation() {
    let fixture = Vfs::new(vec![Mount::loose(&fixture()).unwrap()]);
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    stage_fixture(&fixture, &source);
    let authoring_world = world(&fixture);
    let scene_path = source.join(&authoring_world.space("courtyard").unwrap().scene);
    let mut scene = SpaceScene::from_bytes(&fs::read(&scene_path).unwrap()).unwrap();
    let mut template = scene.placements.pop().unwrap();
    template.pose.translation[0] = -2.0;
    template.pose.translation[2] = 8.0;
    scene.placements = (0..2050)
        .map(|id| {
            let mut placement = template.clone();
            placement.id = format!("dense-{id}");
            placement
        })
        .collect();
    let mut outputs = Vec::new();
    for output in ["forward", "reversed"] {
        fs::write(&scene_path, serde_json::to_vec(&scene).unwrap()).unwrap();
        let destination = scratch.path().join(output);
        cook(
            &source,
            &destination,
            &["--loose", "--placement-pages"],
            None,
        );
        outputs.push(Vfs::new(vec![Mount::loose(&destination).unwrap()]));
        scene.placements.reverse();
    }
    let cooked_world = world(&outputs[0]);
    let index_key = PlacementPages::index_key(&cooked_world.id, "courtyard");
    assert_eq!(
        outputs[0].read(&index_key).unwrap(),
        outputs[1].read(&index_key).unwrap()
    );
    let pages = PlacementPages::read(&outputs[0], cooked_world, "courtyard").unwrap();
    assert_eq!(pages.placement_count(), 2050);
    let mut reloaded = Vec::new();
    let mut counts = Vec::new();
    for page in pages.pages() {
        assert_eq!(page.id.cell, [-1, 0]);
        assert_eq!(page.id.shard as usize, counts.len());
        counts.push(page.placement_count);
        let key = pages.page_key(page.id);
        assert_eq!(
            outputs[0].read(&key).unwrap(),
            outputs[1].read(&key).unwrap()
        );
        reloaded.extend(pages.read_page(page.id).unwrap());
    }
    assert_eq!(counts, [1024, 1024, 2]);
    scene.placements.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(reloaded, scene.placements);
}

fn world(vfs: &Vfs) -> Arc<NativeWorld> {
    let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    if world.representation == mundus_world::WorldRepresentation::Cooked {
        mundus_cook::records::cooked_world_view(vfs, &world).unwrap()
    } else {
        let catalog = portal_lab_catalog(&world, vfs).unwrap();
        Arc::new(NativeWorld::new(world, catalog).unwrap())
    }
}

fn fixture() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab")
}

fn stage_fixture(fixture: &Vfs, source: &Path) {
    for key in fixture.keys().unwrap() {
        let path = source.join(&key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, fixture.read(&key).unwrap()).unwrap();
    }
}

fn cook(source: &Path, destination: &Path, flags: &[&str], layer: Option<&Path>) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_mundus-cook"))
        .args(flags)
        .arg(source)
        .arg(destination)
        .args(layer)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}
