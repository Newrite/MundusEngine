use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use mundus_cook::records::{
    CatalogCacheStatus, open_catalog, prepare_catalog, prepare_catalog_with_resources,
};
use mundus_game::{WeaponLookup, read_weapon};
use mundus_records::{
    Operation, RecordKey, ValueView,
    storage::{AUTHORING_KEY, OperationDocument, PackageDocument, RecordStore},
};
use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::{
    BaseAlpha, TextureAsset, TextureFormat, WORLD_INDEX_FORMAT_VERSION, WORLD_INDEX_KEY,
    WorldIndex,
    records_native::{PreparedModel, PreparedModelSlot, ResourceBindings},
};
use serde_json::{Value, json};

const PRODUCT_KEY: &str = "derived/records/native-catalog-v8.bin";

#[test]
fn registered_rgb_edit_reuses_recipes_and_binds_accepted_texture_slots() {
    let scratch = tempfile::tempdir().unwrap();
    let source = fixture("portal-lab");
    let world = WorldIndex::from_bytes(&fs::read(source.join(WORLD_INDEX_KEY)).unwrap()).unwrap();
    let overlay = scratch.path().join("overlay");
    let mut document = PackageDocument::empty("test.catalog".parse().unwrap());
    document.requires.insert("mundus.core".parse().unwrap(), 1);
    document.requires.insert("mundus.base".parse().unwrap(), 1);
    let objects = [
        ("sculpture", "mundus.base:0x10"),
        ("obelisk", "mundus.base:0x11"),
    ];
    let mut models = Vec::new();
    for (name, object) in objects {
        let key = document.allocate_key().unwrap();
        document.records.push(OperationDocument {
            key: key.clone(),
            schema: "mundus.native.model".parse().unwrap(),
            version: 1,
            editor_id: None,
            op: Operation::Put,
            value: Some(json!({"payload":format!("models/{name}.glb")})),
        });
        document.records.push(OperationDocument {
            key: object.parse().unwrap(),
            schema: "mundus.native.base-object".parse().unwrap(),
            version: 4,
            editor_id: None,
            op: Operation::Put,
            value: Some(json!({"visual":{"geometry":{"kind":"model","model":key}}})),
        });
        let mesh = world.meshes.iter().find(|mesh| mesh.id == name).unwrap();
        models.push((name, key, mesh.key.clone(), mesh.bounds));
    }
    fs::create_dir_all(overlay.join("records")).unwrap();
    fs::write(
        overlay.join(AUTHORING_KEY),
        mundus_records::authoring::render(&document),
    )
    .unwrap();
    let records = Vfs::new(vec![
        Mount::loose(&source).unwrap(),
        Mount::loose(&overlay).unwrap(),
    ]);
    let registry = mundus_cook::records::registry().unwrap();
    let store = RecordStore::open_for_cooking(&records, &registry)
        .unwrap()
        .unwrap();
    let cache = scratch.path().join("cache");
    let descriptors = [
        ("shared-before", [21, 100, 26, 255]),
        ("shared-after", [23, 100, 26, 255]),
        ("private-after", [25, 100, 26, 255]),
    ];
    let prepare = |name, selections: [usize; 2], expected_status| {
        let path = scratch.path().join(name);
        fs::create_dir_all(path.join("textures")).unwrap();
        let mut world = world.clone();
        let selected: std::collections::BTreeSet<_> = selections.iter().copied().collect();
        for index in selected.into_iter().rev() {
            let (id, pixel) = descriptors[index];
            let key = format!("textures/{id}.rgba8");
            fs::write(path.join(&key), pixel).unwrap();
            world.textures.push(TextureAsset {
                id: id.into(),
                key,
                width: 1,
                height: 1,
                format: TextureFormat::BaseColorSrgb,
            });
        }
        let mut resources = ResourceBindings::default();
        for ((_, key, mesh, bounds), index) in models.iter().zip(selections) {
            resources.models.insert(
                key.clone(),
                PreparedModel {
                    bounds: *bounds,
                    slots: vec![PreparedModelSlot {
                        mesh: mesh.clone(),
                        slot: Some("stone".into()),
                        color: [1.0; 3],
                        alpha: BaseAlpha::Opaque {},
                        base_color_texture: Some(format!(
                            "textures/{}.rgba8",
                            descriptors[index].0
                        )),
                        metallic_roughness_texture: None,
                    }],
                },
            );
        }
        let assets = Vfs::new(vec![
            Mount::loose(&source).unwrap(),
            Mount::loose(&path).unwrap(),
        ]);
        let prepared =
            prepare_catalog_with_resources(&assets, &world, &store, Some(&cache), &resources)
                .unwrap();
        assert_eq!(prepared.status, expected_status);
        assert!(
            prepared
                .matches_with_resources(&assets, &world, &store, &resources)
                .unwrap()
        );
        for ((name, _, _, _), index) in models.iter().zip(selections) {
            let base = prepared
                .catalog
                .bases()
                .iter()
                .find(|base| &base.id == name)
                .unwrap();
            let (texture_slot, texture) = world
                .textures
                .iter()
                .enumerate()
                .find(|(_, asset)| asset.id == descriptors[index].0)
                .unwrap();
            assert_eq!(
                base.base_color_texture.as_deref(),
                Some(texture.id.as_str())
            );
            let bound = prepared
                .catalog
                .texture_versions()
                .find(|(slot, _)| *slot == texture_slot)
                .unwrap()
                .1;
            assert_eq!(
                bound.digest,
                *blake3::hash(&descriptors[index].1).as_bytes()
            );
        }
    };
    prepare("cold", [0, 0], CatalogCacheStatus::Built);
    prepare("rgb", [1, 1], CatalogCacheStatus::Private);
    prepare("split", [1, 2], CatalogCacheStatus::Private);
    assert_eq!(fs::read_dir(cache).unwrap().count(), 1);
}

#[test]
fn cooked_world_keeps_bound_definitions_in_records() {
    let scratch = tempfile::tempdir().unwrap();
    let destination = scratch.path().join("world");
    let source = fixture("portal-lab");
    cook(&[&source, &destination]);

    let assets = Vfs::new(vec![Mount::packed(&destination).unwrap()]);
    let header: Value = serde_json::from_slice(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    assert_eq!(header["version"], WORLD_INDEX_FORMAT_VERSION);
    assert!(header.get("base_objects").is_none());
    assert_eq!(header["representation"], "cooked");
    let bindings = header["record_bases"].as_array().unwrap();
    for (name, key) in [
        ("sculpture", "mundus.base:0x10"),
        ("obelisk", "mundus.base:0x11"),
        ("courtyard-floor", "mundus.base:0x22"),
    ] {
        assert!(bindings.iter().any(|binding| {
            binding["id"] == name && binding["definition"] == key && binding["origin"].is_string()
        }));
    }
    for room in ["courtyard", "observatory"] {
        let key = mundus_world::PlacementPages::index_key("portal-lab", room);
        assert!(
            assets.read(&key).is_ok(),
            "missing placement index for {room}"
        );
    }
}

#[test]
fn cook_rejects_bound_world_without_a_records_profile() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    let world = source.join(WORLD_INDEX_KEY);
    fs::create_dir_all(world.parent().unwrap()).unwrap();
    fs::copy(fixture("portal-lab").join(WORLD_INDEX_KEY), world).unwrap();
    let destination = scratch.path().join("world");

    let result = command().args([&source, &destination]).output().unwrap();
    assert!(!result.status.success());
    let diagnostic = String::from_utf8_lossy(&result.stderr);
    assert!(
        diagnostic.contains("requires an accepted Records profile for record_bases"),
        "{diagnostic}"
    );
    assert!(!destination.join("active.idx").exists());
}

#[test]
fn records_pack_preserves_identity_when_the_manifest_file_is_renamed() {
    let scratch = tempfile::tempdir().unwrap();
    let input = scratch.path().join("first-name.kdl");
    let renamed = scratch.path().join("different-name.kdl");
    let first = scratch.path().join("first-pack");
    let second = scratch.path().join("second-pack");
    let source = fs::read_to_string(fixture("portal-lab-records-mod").join(AUTHORING_KEY)).unwrap();
    fs::write(&input, source).unwrap();
    cook(&[Path::new("records-pack"), &input, &first]);
    fs::rename(&input, &renamed).unwrap();
    cook(&[Path::new("records-pack"), &renamed, &second]);

    let base_pack = scratch.path().join("base");
    cook(&[&fixture("portal-lab"), &base_pack]);
    let base = Mount::packed(&base_pack).unwrap();
    let key = "mundus.base:0x2".parse::<RecordKey>().unwrap();
    let mut bodies = Vec::new();
    for path in [first, second] {
        let mount = Mount::packed(&path).unwrap();
        let detached = Vfs::new(vec![mount.clone()]);
        let manifest: Value =
            serde_json::from_slice(&detached.read("records/packed/manifest.json").unwrap())
                .unwrap();
        let files = manifest["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "the overlay publishes only its own package");
        let bytes = detached.read(files[0].as_str().unwrap()).unwrap();
        let package = mundus_records::mrec::inspect(&bytes).unwrap();
        assert_eq!(package.id.as_str(), "newrite.weapons");
        assert!(package.schemas.is_empty());

        let profile = Vfs::new(vec![base.clone(), mount]);
        let (_, store) = open_catalog(&profile).unwrap().unwrap();
        let material = store.registry().get("mundus.native.material").unwrap();
        assert!(package.imports.contains(&material.import()));
        let mundus_records::Lookup::Found(winner) = store.snapshot().outcome(&key) else {
            panic!("expected the original weapon key");
        };
        assert_eq!(
            store.snapshot().package(winner.provider).unwrap().as_str(),
            "newrite.weapons"
        );
        bodies.push(store.view(&key).unwrap().to_document());
    }
    assert_eq!(bodies[0]["damage"], 12);
    assert_eq!(bodies[0], bodies[1]);
}

#[test]
fn interleaved_overlay_flags_follow_the_viewer_profile_order() {
    let scratch = tempfile::tempdir().unwrap();
    let world_overlay = scratch.path().join("world-overlay");
    let destination = scratch.path().join("pack");
    write_package(&world_overlay, weapon_override());
    cook(&[
        Path::new("--records-overlay"),
        &fixture("portal-lab-records-mod"),
        Path::new("--overlay"),
        &world_overlay,
        &fixture("portal-lab"),
        &destination,
    ]);

    let pack = Vfs::new(vec![Mount::packed(&destination).unwrap()]);
    let (_, store) = open_catalog(&pack).unwrap().unwrap();
    let key = "mundus.base:0x2".parse::<RecordKey>().unwrap();
    let WeaponLookup::Found(weapon, _) = read_weapon(&store, &key).unwrap() else {
        panic!("expected weapon from the last overlay");
    };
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

    write_package(&writable, weapon_override());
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
    let (_, store) = open_catalog(&current).unwrap().unwrap();
    let key = "mundus.base:0x2".parse::<RecordKey>().unwrap();
    let WeaponLookup::Found(weapon, _) = read_weapon(&store, &key).unwrap() else {
        panic!("expected the edited weapon");
    };
    assert_eq!(weapon.damage, 37);
    assert_eq!(weapon.visual_base.to_string(), "mundus.base:0x10");

    let published_index = fs::read(destination.join("active.idx")).unwrap();
    write_package(
        &writable,
        OperationDocument {
            key: "mundus.base:0x1".parse().unwrap(),
            schema: "mundus.native.material".parse().unwrap(),
            version: 1,
            editor_id: None,
            op: Operation::Remove,
            value: None,
        },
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
    let world = Arc::new(WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let catalog = Vfs::new(vec![base_mount.clone(), Mount::packed(&renamed).unwrap()]);
    let (_, store) = open_catalog(&catalog).unwrap().unwrap();
    let prepared = prepare_catalog(&assets, &world, &store, Some(&cache)).unwrap();
    assert_eq!(prepared.status, CatalogCacheStatus::Built);
    assert_eq!(prepared.texture_count, 2);
    for surface in prepared.catalog.bases() {
        if matches!(surface.id.as_str(), "sculpture" | "obelisk") {
            assert_eq!(surface.color, [0.2, 0.7, 0.9]);
            assert_eq!(surface.base_color_texture.as_deref(), Some("solar"));
        }
    }
    prepared.catalog.check_world(&world).unwrap();
    assert_eq!(
        prepare_catalog(&assets, &world, &store, Some(&cache))
            .unwrap()
            .status,
        CatalogCacheStatus::Private
    );

    let ordinary_output = scratch.path().join("cooked-with-overlay");
    cook(&[
        Path::new("--records-overlay"),
        &renamed,
        &fixture("portal-lab"),
        &ordinary_output,
    ]);
    let ordinary = Vfs::new(vec![Mount::packed(&ordinary_output).unwrap()]);
    let (_, cooked_store) = open_catalog(&ordinary).unwrap().unwrap();
    let cooked = prepare_catalog(&ordinary, &world, &cooked_store, None).unwrap();
    assert_eq!(cooked.status, CatalogCacheStatus::Shipped);
    assert_eq!(prepared.catalog, cooked.catalog);
    let key = "mundus.base:0x2".parse::<RecordKey>().unwrap();
    assert_eq!(
        store.view(&key).unwrap().to_document(),
        cooked_store.view(&key).unwrap().to_document(),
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
    let changed = prepare_catalog(&updated, &world, &store, Some(&cache)).unwrap();
    assert_eq!(changed.status, CatalogCacheStatus::Built);
    assert_ne!(
        changed.catalog.texture_versions().collect::<Vec<_>>(),
        prepared.catalog.texture_versions().collect::<Vec<_>>()
    );
    let affected = changed.catalog.changed_base_slots(&prepared.catalog);
    let mut names = affected
        .iter()
        .map(|&slot| prepared.catalog.base(slot).unwrap().id.as_str())
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(names, ["obelisk", "observatory-orrery-sun", "sculpture"]);
    assert!(
        changed
            .catalog
            .changed_geometry_base_slots(&prepared.catalog)
            .is_empty()
    );
    for slot in affected {
        assert_eq!(changed.catalog.base(slot), prepared.catalog.base(slot));
    }
    assert_eq!(
        prepare_catalog(&updated, &world, &store, Some(&cache))
            .unwrap()
            .status,
        CatalogCacheStatus::Private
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
    let (_, store) = open_catalog(&assets).unwrap().unwrap();
    let shipped = prepare_catalog(&assets, &world, &store, None).unwrap();
    assert_eq!(shipped.status, CatalogCacheStatus::Shipped);

    let corrupted_root = scratch.path().join("corrupt");
    let corrupted_key = corrupted_root.join(PRODUCT_KEY);
    fs::create_dir_all(corrupted_key.parent().unwrap()).unwrap();
    fs::write(corrupted_key, [0; 120]).unwrap();
    let corrupted = Vfs::new(vec![base, Mount::loose(&corrupted_root).unwrap()]);
    let repaired = prepare_catalog(&corrupted, &world, &store, None).unwrap();
    assert_eq!(repaired.status, CatalogCacheStatus::Built);
    assert_eq!(repaired.catalog, shipped.catalog);
}

#[test]
fn shipped_catalog_reuses_exact_native_inputs_when_origin_and_unreferenced_assets_change() {
    let scratch = tempfile::tempdir().unwrap();
    let destination = scratch.path().join("world");
    cook(&[&fixture("portal-lab"), &destination]);
    let assets = Vfs::new(vec![Mount::packed(&destination).unwrap()]);
    let mut world = WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let (_, store) = open_catalog(&assets).unwrap().unwrap();

    let slot = world
        .record_bases
        .iter()
        .position(|binding| binding.id == "sculpture")
        .unwrap();
    world.record_bases[slot].origin = Some("new provenance".into());
    let mut other = world.textures[0].clone();
    other.id = "unused-test-texture".into();
    other.key = "textures/unused-test-texture.rgba8".into();
    world.textures.push(other);
    let repaired = prepare_catalog(&assets, &world, &store, None).unwrap();
    assert_eq!(repaired.status, CatalogCacheStatus::Shipped);
    assert_eq!(
        repaired.catalog.base(slot).unwrap().origin.as_deref(),
        Some("new provenance")
    );
}

#[test]
fn corrupt_mrec_rejects_reopen_without_changing_the_accepted_snapshot() {
    let scratch = tempfile::tempdir().unwrap();
    let destination = scratch.path().join("world");
    cook(&[&fixture("portal-lab"), &destination]);
    let assets = Vfs::new(vec![Mount::packed(&destination).unwrap()]);
    let world = WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let (_, store) = open_catalog(&assets).unwrap().unwrap();
    assert_eq!(
        prepare_catalog(&assets, &world, &store, None)
            .unwrap()
            .status,
        CatalogCacheStatus::Shipped
    );

    let blob = assets.read("records/packed/00000000.mrec").unwrap();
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

    let reopened = Vfs::new(vec![Mount::packed(&destination).unwrap()]);
    let error = open_catalog(&reopened)
        .err()
        .expect("damaged MREC must reject profile opening");
    assert!(error.to_string().contains(".mrec"), "{error}");
    let key = "mundus.base:0x2".parse::<RecordKey>().unwrap();
    let WeaponLookup::Found(weapon, _) = read_weapon(&store, &key).unwrap() else {
        panic!("expected previous weapon after failed reopen");
    };
    assert_eq!(weapon.damage, 10);
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../data")
        .join(name)
}

fn weapon_override() -> OperationDocument {
    OperationDocument {
        key: "mundus.base:0x2".parse().unwrap(),
        schema: "mundus.game.weapon-definition".parse().unwrap(),
        version: 1,
        editor_id: None,
        op: Operation::Put,
        value: Some(json!({"visualBase":"mundus.base:0x10","damage":37,"massGrams":800})),
    }
}

fn write_package(root: &Path, record: OperationDocument) {
    let path = root.join(mundus_records::storage::AUTHORING_KEY);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut document = PackageDocument::empty("acceptance.writable".parse().unwrap());
    document.requires.extend([
        ("mundus.base".parse().unwrap(), 1),
        ("mundus.core".parse().unwrap(), 1),
    ]);
    document.records.push(record);
    fs::write(path, mundus_records::authoring::render(&document)).unwrap();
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

#[test]
fn installed_compile_preserves_publication_history_and_uses_embedded_schemas() {
    use mundus_cook::records::installation::{
        GameRoot, MANIFEST, MANIFEST_VERSION, PackageManifest, Profile, write_json,
    };
    use mundus_records::{Registry, mrec, storage::PackageDocument};

    let scratch = tempfile::tempdir().unwrap();
    let root = GameRoot::resolve(Some(scratch.path())).unwrap();
    let root_path = root.path();
    let profiles = root_path.join("Profiles/Default");
    let mut profile = Profile {
        version: 2,
        world: "mundus.base:0xa0".parse().unwrap(),
        packages: vec!["Data/Core".into(), "Data/Game".into()],
        config: None,
    };
    write_json(&profiles.join("Profile.json"), &profile).unwrap();
    for (folder, id) in [("Core", "mundus.core"), ("Game", "mundus.base")] {
        let folder = root_path.join("Data").join(folder);
        let document = PackageDocument::empty(id.parse().unwrap());
        let manifest = PackageManifest {
            version: MANIFEST_VERSION,
            id: document.id.clone(),
            release: 1,
            records: Some("Records.mrec".into()),
            requires: None,
            imports: None,
            schemas: vec![],
            assets: vec![],
            placements: vec![],
            terrain: vec![],
        };
        write_json(&folder.join(MANIFEST), &manifest).unwrap();
        fs::write(
            folder.join("Records.mrec"),
            mrec::encode(&document, &[], &[], &Registry::new()).unwrap(),
        )
        .unwrap();
    }
    let package = "Data/Mods/Example";
    let paths = root_path.join(package);
    let schemas = paths.join("Schemas");
    let schema = schemas.join("Example.kdl");
    fs::create_dir_all(&schemas).unwrap();
    fs::write(
        &schema,
        r#"
record "acceptance.entry" 1 {
    field 1 "cost" "u32"
}
record "acceptance.other" 1 {
    field 1 "cost" "u32"
}
"#,
    )
    .unwrap();
    let mut manifest = PackageManifest {
        version: MANIFEST_VERSION,
        id: "acceptance.mod".parse().unwrap(),
        release: 1,
        records: Some("Records.mrec".into()),
        requires: None,
        imports: None,
        schemas: vec!["Schemas/Example.kdl".into()],
        assets: vec![],
        placements: vec![],
        terrain: vec![],
    };
    write_json(&paths.join(MANIFEST), &manifest).unwrap();
    let source = "Projects/Test.kdl";
    fs::create_dir_all(root_path.join("Projects")).unwrap();
    let source_body = r#"
package "acceptance.mod" version=1 release=1 next="0x2" {
    put "acceptance.mod:0x1" "acceptance.entry" version=1 {
        field "cost" 11
    }
}
"#;
    let source_path = root_path.join(source);
    fs::write(&source_path, source_body).unwrap();
    let args = [
        Path::new("records-compile"),
        root_path,
        Path::new(package),
        Path::new(source),
    ];
    cook(&args);
    let original = manifest.records_path(&paths).unwrap();
    let expected = fs::read(&original).unwrap();
    manifest.records = Some("Renamed.mrec".into());
    let renamed = manifest.records_path(&paths).unwrap();
    fs::rename(&original, &renamed).unwrap();
    write_json(&paths.join(MANIFEST), &manifest).unwrap();
    profile.packages.push(package.into());
    write_json(&profiles.join("Profile.json"), &profile).unwrap();

    fs::write(
        &source_path,
        source_body.replace("acceptance.entry", "acceptance.other"),
    )
    .unwrap();
    let rejected = command().args(args).output().unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("cannot change record type"));
    assert_eq!(fs::read(&renamed).unwrap(), expected);

    fs::remove_file(schema).unwrap();
    let prepared = root.read_profile("Default").unwrap().open(None).unwrap();
    let key = "acceptance.mod:0x1".parse::<RecordKey>().unwrap();
    let store = prepared.records;
    assert_eq!(cost(&store, &key), 11);
}

#[test]
fn installed_editor_keeps_writable_profile_slot_and_dependents() {
    use mundus_cook::records::installation::{
        GameRoot, MANIFEST, MANIFEST_VERSION, PackageManifest, Profile, write_json,
    };
    use mundus_records::{
        Operation, Registry, mrec, parse_schemas,
        storage::{OperationDocument, PackageDocument, WritablePackage},
    };

    let scratch = tempfile::tempdir().unwrap();
    let root = GameRoot::resolve(Some(scratch.path())).unwrap();
    let game_id = "test.game".parse().unwrap();
    let writer_id = "mundus.editor".parse().unwrap();
    let addon_id = "test.addon".parse().unwrap();
    let source = r#"
record "test.game.entry" 1 {
    field 1 "cost" "u32"
    field 2 "partner" "ref" target="test.game.entry" optional=#true
}
"#;
    let schemas = parse_schemas(&game_id, source).unwrap();
    let schema = &schemas[0];
    let mut registry = Registry::new();
    registry.register(schema.clone()).unwrap();
    let put = |key, value| OperationDocument {
        key,
        value: Some(value),
        schema: schema.id.clone(),
        version: 1,
        editor_id: None,
        op: Operation::Put,
    };
    let core = PackageDocument::empty("test.core".parse().unwrap());
    let mut game = PackageDocument::empty(game_id);
    let key = game.allocate_key().unwrap();
    game.records.push(put(key.clone(), json!({"cost": 10})));
    let mut writer = PackageDocument::empty(writer_id);
    writer.requires.insert(game.id.clone(), 1);
    let writer_key = writer.allocate_key().unwrap();
    writer
        .records
        .push(put(writer_key.clone(), json!({"cost": 21})));
    writer.records.push(put(key.clone(), json!({"cost": 20})));
    let mut addon = PackageDocument::empty(addon_id);
    addon
        .requires
        .extend([(game.id.clone(), 1), (writer.id.clone(), 1)]);
    addon
        .records
        .push(put(key.clone(), json!({"cost": 30, "partner": writer_key})));

    let writer_path = root.path().join("Data/Mods/Writer");
    let imports = [schema.import()];
    let packages = [
        ("Data/Core", &core, &[][..], &[][..]),
        ("Data/Game", &game, schemas.as_slice(), &[][..]),
        ("Data/Mods/Writer", &writer, &[][..], imports.as_slice()),
        ("Data/Mods/Addon", &addon, &[][..], imports.as_slice()),
    ];
    for (folder, document, schemas, imports) in packages {
        let dir = root.path().join(folder);
        let manifest = PackageManifest {
            version: MANIFEST_VERSION,
            id: document.id.clone(),
            release: 1,
            records: Some("Records.mrec".into()),
            requires: None,
            imports: None,
            schemas: vec![],
            assets: (document.id == writer.id || document.id == addon.id)
                .then(|| "Assets".into())
                .into_iter()
                .collect(),
            placements: vec![],
            terrain: vec![],
        };
        write_json(&dir.join(MANIFEST), &manifest).unwrap();
        fs::write(
            manifest.records_path(&dir).unwrap(),
            mrec::encode(document, schemas, imports, &registry).unwrap(),
        )
        .unwrap();
        if !manifest.assets.is_empty() {
            let asset_source = tempfile::tempdir().unwrap();
            fs::write(asset_source.path().join("shared.bin"), folder).unwrap();
            mundus_vfs::publish(
                &Vfs::new(vec![Mount::loose(asset_source.path()).unwrap()]),
                &dir.join("Assets"),
            )
            .unwrap();
        }
    }
    let mut profile = Profile {
        version: 2,
        world: "mundus.base:0xa0".parse().unwrap(),
        config: None,
        packages: packages
            .iter()
            .map(|(folder, ..)| PathBuf::from(*folder))
            .collect(),
    };
    let profile_path = root.path().join("Profiles/Default/Profile.json");
    write_json(&profile_path, &profile).unwrap();
    let open_editor = || {
        root.read_profile("Default")
            .unwrap()
            .open(Some(&writer_path))
            .unwrap()
    };
    let initial = open_editor();
    assert_eq!(cost(&initial.records, &key), 30);
    assert_eq!(cost(&initial.records, &writer_key), 21);
    assert_eq!(
        initial.asset_paths,
        [
            writer_path.join("Assets"),
            root.path().join("Data/Mods/Addon/Assets")
        ]
    );
    let assets = Vfs::new(initial.asset_mounts);
    assert_eq!(assets.read("shared.bin").unwrap(), b"Data/Mods/Addon");
    let stamp = initial
        .records
        .stamp_excluding_package_payload(&writer.id)
        .unwrap();

    let mut writable =
        WritablePackage::open_with_registry(&writer_path, writer.id.clone(), &registry).unwrap();
    assert_eq!(initial.writable_predecessor, writable.predecessor());
    let mut edit = writable.document().clone();
    edit.records
        .iter_mut()
        .find(|row| row.key == writer_key)
        .unwrap()
        .value = Some(json!({"cost": 22}));
    let preview = initial.records.with_writable(&edit, &registry).unwrap();
    assert_eq!(cost(&preview, &key), 30);
    assert_eq!(cost(&preview, &writer_key), 22);
    writable.save(&edit, &registry).unwrap();
    let reopened = open_editor();
    assert_ne!(reopened.writable_predecessor, initial.writable_predecessor);
    assert_eq!(reopened.writable_predecessor, writable.predecessor());
    assert_eq!(
        reopened
            .records
            .stamp_excluding_package_payload(&writer.id)
            .unwrap(),
        stamp
    );
    assert_eq!(cost(&reopened.records, &writer_key), 22);
    assert_eq!(
        cost(
            &root
                .read_profile("Default")
                .unwrap()
                .open(None)
                .unwrap()
                .records,
            &key
        ),
        30
    );

    profile.packages.swap(1, 2);
    write_json(&profile_path, &profile).unwrap();
    assert_ne!(
        open_editor()
            .records
            .stamp_excluding_package_payload(&writer.id)
            .unwrap(),
        stamp
    );

    let replacer_id = "test.files-only".parse().unwrap();
    let replacer_dir = root.path().join("Data/Mods/Files");
    let replacer_assets = replacer_dir.join("Assets");
    fs::create_dir_all(&replacer_assets).unwrap();
    fs::write(
        replacer_assets.join("shared.bin"),
        b"files-only replacement",
    )
    .unwrap();
    write_json(
        &replacer_dir.join(MANIFEST),
        &PackageManifest {
            version: MANIFEST_VERSION,
            id: replacer_id,
            release: 1,
            records: None,
            requires: Some([(addon.id, 1)].into_iter().collect()),
            imports: None,
            schemas: Vec::new(),
            assets: vec!["Assets".into()],
            placements: vec![],
            terrain: vec![],
        },
    )
    .unwrap();
    // Resolution puts the file-only package after its dependency even when
    // it appeared first in the profile. There is no MREC in that package.
    profile.packages.insert(0, "Data/Mods/Files".into());
    write_json(&profile_path, &profile).unwrap();
    let initial = open_editor();
    assert_eq!(initial.asset_paths.last(), Some(&replacer_assets));
    assert!(Vfs::new(initial.asset_mounts.clone()).is_packed_snapshot());
    assert_eq!(
        Vfs::new(initial.asset_mounts).read("shared.bin").unwrap(),
        b"files-only replacement",
    );
    assert_eq!(cost(&initial.records, &key), 30);
}

fn cost(store: &RecordStore, key: &RecordKey) -> u32 {
    store
        .view(key)
        .unwrap()
        .fields()
        .field_by_id(1)
        .and_then(ValueView::as_u32)
        .unwrap()
}
