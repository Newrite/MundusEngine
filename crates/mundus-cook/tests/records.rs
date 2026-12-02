use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use mundus_cook::records::{SurfaceCacheStatus, open_catalog, prepare_surfaces};
use mundus_game::WeaponDefinition;
use mundus_records::{RecordKey, storage::PACKAGE_KEY};
use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::{WORLD_INDEX_KEY, WorldIndex};
use serde_json::{Value, json};

const PRODUCT_KEY: &str = "derived/records/native-surfaces-v1.bin";

#[test]
fn records_pack_preserves_identity_when_the_manifest_file_is_renamed() {
    let scratch = tempfile::tempdir().unwrap();
    let input = scratch.path().join("first-name.json");
    let renamed = scratch.path().join("different-name.json");
    let first = scratch.path().join("first-pack");
    let second = scratch.path().join("second-pack");
    fs::copy(fixture("portal-lab-records-mod").join(PACKAGE_KEY), &input).unwrap();
    cook(&[Path::new("records-pack"), &input, &first]);
    fs::rename(&input, &renamed).unwrap();
    cook(&[Path::new("records-pack"), &renamed, &second]);

    let base = Mount::loose(&fixture("portal-lab")).unwrap();
    let key = "mundus.base:0x2".parse::<RecordKey>().unwrap();
    let mut bodies = Vec::new();
    for path in [first, second] {
        let profile = Vfs::new(vec![base.clone(), Mount::packed(&path).unwrap()]);
        let (registry, store) = open_catalog(&profile).unwrap().unwrap();
        let mundus_records::Lookup::Found(winner) = store.snapshot().outcome(&key) else {
            panic!("expected the original weapon key");
        };
        assert_eq!(
            store.snapshot().package(winner.provider).unwrap().as_str(),
            "newrite.weapons"
        );
        bodies.push(store.read(&key, &registry).unwrap().unwrap());
    }
    assert_eq!(bodies[0]["damage"], 12);
    assert_eq!(bodies[0], bodies[1]);
}

#[test]
fn interleaved_overlay_flags_follow_the_viewer_profile_order() {
    let scratch = tempfile::tempdir().unwrap();
    let world_overlay = scratch.path().join("world-overlay");
    let destination = scratch.path().join("pack");
    write_package(
        &world_overlay,
        json!([{
            "key":"mundus.base:0x2",
            "schema":"mundus.game.weapon-definition",
            "version":1,
            "op":"put",
            "value":{"visualBase":"mundus.base:0x10","damage":37,"massGrams":800}
        }]),
    );
    cook(&[
        Path::new("--records-overlay"),
        &fixture("portal-lab-records-mod"),
        Path::new("--overlay"),
        &world_overlay,
        &fixture("portal-lab"),
        &destination,
    ]);

    let pack = Vfs::new(vec![Mount::packed(&destination).unwrap()]);
    let (registry, store) = open_catalog(&pack).unwrap().unwrap();
    let key = "mundus.base:0x2".parse::<RecordKey>().unwrap();
    let weapon = store
        .read_typed::<WeaponDefinition>(&key, &registry)
        .unwrap()
        .unwrap();
    assert_eq!(weapon.damage, 12);
}

#[test]
fn ordinary_cook_reuses_native_preparation_after_gameplay_only_edit() {
    let scratch = tempfile::tempdir().unwrap();
    let destination = scratch.path().join("world");
    let writable = scratch.path().join("edits");
    let source = fixture("portal-lab");
    assert!(cook(&[&source, &destination]).contains("Native surface product Built"));
    let original = Vfs::new(vec![Mount::packed(&destination).unwrap()]);

    write_package(
        &writable,
        json!([{
            "key":"mundus.base:0x2",
            "schema":"mundus.game.weapon-definition",
            "version":1,
            "op":"put",
            "value":{"visualBase":"mundus.base:0x10","damage":37,"massGrams":800}
        }]),
    );
    let result = cook(&[&source, &destination, &writable]);
    assert!(
        result.contains("Native surface product Private"),
        "{result}"
    );
    assert!(
        result.contains("Scene products built=0 reused=2"),
        "{result}"
    );

    let current = Vfs::new(vec![Mount::packed(&destination).unwrap()]);
    assert_eq!(
        original.read(PRODUCT_KEY).unwrap(),
        current.read(PRODUCT_KEY).unwrap()
    );
    assert_eq!(
        original.read(WORLD_INDEX_KEY).unwrap(),
        current.read(WORLD_INDEX_KEY).unwrap()
    );
    let (registry, store) = open_catalog(&current).unwrap().unwrap();
    let key = "mundus.base:0x2".parse::<RecordKey>().unwrap();
    let weapon = store
        .read_typed::<WeaponDefinition>(&key, &registry)
        .unwrap()
        .unwrap();
    assert_eq!(weapon.damage, 37);
    assert_eq!(weapon.visual_base.key().to_string(), "mundus.base:0x10");

    let published_index = fs::read(destination.join("active.idx")).unwrap();
    write_package(
        &writable,
        json!([{
            "key":"mundus.base:0x1",
            "schema":"mundus.native.material",
            "version":1,
            "op":"remove"
        }]),
    );
    let error = command()
        .args([&source, &destination, &writable])
        .output()
        .unwrap();
    assert!(!error.status.success());
    assert!(String::from_utf8_lossy(&error.stderr).contains("mundus.base:0x1"));
    assert_eq!(
        fs::read(destination.join("active.idx")).unwrap(),
        published_index
    );
}

#[test]
fn packed_overlay_and_replaced_texture_invalidate_only_the_surface_product() {
    let scratch = tempfile::tempdir().unwrap();
    let destination = scratch.path().join("world");
    let overlay = scratch.path().join("overlay");
    let cache = scratch.path().join("cache");
    cook(&[&fixture("portal-lab"), &destination]);
    cook(&[
        Path::new("records-pack"),
        &fixture("portal-lab-records-mod"),
        &overlay,
    ]);
    let renamed = scratch.path().join("renamed-overlay");
    fs::rename(&overlay, &renamed).unwrap();

    let base_mount = Mount::packed(&destination).unwrap();
    let assets = Vfs::new(vec![base_mount.clone()]);
    let world = WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let catalog = Vfs::new(vec![base_mount.clone(), Mount::packed(&renamed).unwrap()]);
    let (registry, store) = open_catalog(&catalog).unwrap().unwrap();
    let prepared = prepare_surfaces(&assets, &world, &store, &registry, Some(&cache)).unwrap();
    assert_eq!(prepared.status, SurfaceCacheStatus::Built);
    assert_eq!(prepared.texture_count, 1);
    for (slot, base) in world.base_objects.iter().enumerate() {
        let surface = prepared.table.base(slot, &world);
        if matches!(base.id.as_str(), "sculpture" | "obelisk") {
            assert_eq!(surface.color, [0.2, 0.7, 0.9]);
            assert_eq!(surface.base_color_texture.as_deref(), Some("solar"));
        } else {
            assert_eq!(surface.as_ref(), base);
        }
    }
    assert_eq!(
        prepare_surfaces(&assets, &world, &store, &registry, Some(&cache))
            .unwrap()
            .status,
        SurfaceCacheStatus::Private
    );

    let ordinary_output = scratch.path().join("cooked-with-overlay");
    cook(&[
        Path::new("--records-overlay"),
        &renamed,
        &fixture("portal-lab"),
        &ordinary_output,
    ]);
    let ordinary = Vfs::new(vec![Mount::packed(&ordinary_output).unwrap()]);
    let (cooked_registry, cooked_store) = open_catalog(&ordinary).unwrap().unwrap();
    let cooked =
        prepare_surfaces(&ordinary, &world, &cooked_store, &cooked_registry, None).unwrap();
    assert_eq!(cooked.status, SurfaceCacheStatus::Shipped);
    assert_eq!(prepared.table, cooked.table);
    let key = "mundus.base:0x2".parse::<RecordKey>().unwrap();
    assert_eq!(
        store.read(&key, &registry).unwrap(),
        cooked_store.read(&key, &cooked_registry).unwrap()
    );

    let texture = world
        .textures
        .iter()
        .find(|texture| texture.id == "solar")
        .unwrap();
    let replacement = scratch.path().join("texture-bytes");
    let key = replacement.join(&texture.key);
    fs::create_dir_all(key.parent().unwrap()).unwrap();
    let mut bytes = assets.read(&texture.key).unwrap();
    bytes[0] ^= 1;
    fs::write(&key, bytes).unwrap();

    let replacement_pack = scratch.path().join("texture-bytes-pack");
    publish(
        &Vfs::new(vec![Mount::loose(&replacement).unwrap()]),
        &replacement_pack,
    )
    .unwrap();
    let updated = Vfs::new(vec![base_mount, Mount::packed(&replacement_pack).unwrap()]);
    assert_eq!(
        updated.read(WORLD_INDEX_KEY).unwrap(),
        assets.read(WORLD_INDEX_KEY).unwrap()
    );
    let changed = prepare_surfaces(&updated, &world, &store, &registry, Some(&cache)).unwrap();
    assert_eq!(changed.status, SurfaceCacheStatus::Built);
    assert_eq!(changed.table, prepared.table);
    assert_eq!(
        prepare_surfaces(&updated, &world, &store, &registry, Some(&cache))
            .unwrap()
            .status,
        SurfaceCacheStatus::Private
    );
}

#[test]
fn corrupt_shipped_projection_rebuilds_from_the_required_records() {
    let scratch = tempfile::tempdir().unwrap();
    let destination = scratch.path().join("world");
    cook(&[&fixture("portal-lab"), &destination]);
    let base = Mount::packed(&destination).unwrap();
    let assets = Vfs::new(vec![base.clone()]);
    let world = WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let (registry, store) = open_catalog(&assets).unwrap().unwrap();
    let shipped = prepare_surfaces(&assets, &world, &store, &registry, None).unwrap();
    assert_eq!(shipped.status, SurfaceCacheStatus::Shipped);

    let corrupted_root = scratch.path().join("corrupt");
    let corrupted_key = corrupted_root.join(PRODUCT_KEY);
    fs::create_dir_all(corrupted_key.parent().unwrap()).unwrap();
    fs::write(corrupted_key, [0; 120]).unwrap();
    let corrupted = Vfs::new(vec![base, Mount::loose(&corrupted_root).unwrap()]);
    let repaired = prepare_surfaces(&corrupted, &world, &store, &registry, None).unwrap();
    assert_eq!(repaired.status, SurfaceCacheStatus::Built);
    assert_eq!(repaired.table, shipped.table);
}

#[test]
fn corrupt_required_native_winner_fails_even_with_a_warm_projection() {
    let scratch = tempfile::tempdir().unwrap();
    let destination = scratch.path().join("world");
    cook(&[&fixture("portal-lab"), &destination]);
    let assets = Vfs::new(vec![Mount::packed(&destination).unwrap()]);
    let world = WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let (registry, store) = open_catalog(&assets).unwrap().unwrap();
    assert_eq!(
        prepare_surfaces(&assets, &world, &store, &registry, None)
            .unwrap()
            .status,
        SurfaceCacheStatus::Shipped
    );

    let blob = assets.read("records/packed/00000000.bin").unwrap();
    let (shard, offset) = fs::read_dir(&destination)
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            if path.extension()?.to_str()? != "raw" {
                return None;
            }
            let bytes = fs::read(&path).unwrap();
            let offset = bytes
                .windows(blob.len())
                .position(|candidate| candidate == blob)?;
            Some((path, offset))
        })
        .next()
        .expect("record blob extent in a VFS shard");
    let mut file = fs::OpenOptions::new().write(true).open(shard).unwrap();
    file.seek(SeekFrom::Start(offset as u64)).unwrap();
    file.write_all(&[blob[0] ^ 1]).unwrap();
    file.sync_all().unwrap();
    drop(file);

    let error = prepare_surfaces(&assets, &world, &store, &registry, None)
        .err()
        .expect("damaged native winner must reject a warm projection");
    assert!(error.to_string().contains("mundus.base:0x1"), "{error}");
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../data")
        .join(name)
}

fn write_package(root: &Path, records: Value) {
    let path = root.join(PACKAGE_KEY);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = json!({
        "version":1,
        "id":"acceptance.writable",
        "release":1,
        "requires":{"mundus.base":1},
        "ledger":{"next":"0x1"},
        "records":records
    });
    fs::write(path, serde_json::to_vec(&body).unwrap()).unwrap();
}

fn command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mundus-cook"))
}

fn cook(arguments: &[&Path]) -> String {
    let result = command().args(arguments).output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}
