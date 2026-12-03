use std::{fs, path::Path, sync::Arc};

use mundus_records::{
    Registry, authoring,
    storage::{AUTHORING_KEY, PackageDocument, RecordStore},
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    BaseAlpha, CookOptions, PlacementPages, WORLD_INDEX_KEY, WorldIndex,
    records_native::{self, SurfaceTable},
};
use serde_json::{Value, json};

const INDEX: &[u8] = include_bytes!("../../../data/portal-lab/world/portal-lab/index.json");
const BASE: &str = include_str!("../../../data/portal-lab/records/package.kdl");
const MOD: &str = include_str!("../../../data/portal-lab-records-mod/records/package.kdl");

fn native_only(text: &str) -> Value {
    let mut document = serde_json::to_value(authoring::parse(text).unwrap()).unwrap();
    document["records"]
        .as_array_mut()
        .unwrap()
        .retain(|record| record["key"] != "mundus.base:0x2");
    document
}

fn mount(root: &Path, document: &Value) -> Mount {
    fs::create_dir_all(root.join("records")).unwrap();
    let document: PackageDocument = serde_json::from_value(document.clone()).unwrap();
    fs::write(root.join(AUTHORING_KEY), authoring::render(&document)).unwrap();
    Mount::loose(root).unwrap()
}

fn slot(world: &WorldIndex, id: &str) -> usize {
    world
        .base_objects
        .iter()
        .position(|base| base.id == id)
        .unwrap()
}

fn project(
    world: &WorldIndex,
    source: &Value,
    overlay: Option<&Value>,
) -> Result<SurfaceTable, String> {
    let assets = Vfs::new(vec![Mount::loose(&source_root()).unwrap()]);
    project_using(world, source, overlay, &assets, None)
}

fn source_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab")
}

#[test]
fn alpha_projection_rejects_an_extra_field_admitted_by_its_descriptor() {
    let world = WorldIndex::from_bytes(INDEX).unwrap();
    let mut source = native_only(BASE);
    source["records"][0]["value"]["alpha"] = json!({"mode": "opaque", "extra": true});
    let root = tempfile::tempdir().unwrap();
    let records = Vfs::new(vec![mount(root.path(), &source)]);
    let assets = Vfs::new(vec![Mount::loose(&source_root()).unwrap()]);

    let source_schema = include_str!("../../../data/portal-lab/schemas/core.kdl").replace(
        "field 3 \"opacity\" \"f32\" min=0.0 max=1.0 optional=#true",
        "field 3 \"opacity\" \"f32\" min=0.0 max=1.0 optional=#true\n        field 4 \"extra\" \"bool\" optional=#true",
    );
    let mut registry = Registry::new();
    let owner = "mundus.core".parse().unwrap();
    for descriptor in mundus_records::parse_schemas(&owner, &source_schema).unwrap() {
        registry.register(descriptor).unwrap();
    }

    let store = RecordStore::open_for_cooking(&records, &registry)
        .unwrap()
        .unwrap();
    let error = SurfaceTable::build(&world, &store, store.registry(), &assets, None).unwrap_err();
    assert!(
        error.contains("unexpected field extra for material alpha mode opaque"),
        "{error}"
    );
}

fn project_using(
    world: &WorldIndex,
    source: &Value,
    overlay: Option<&Value>,
    assets: &Vfs,
    previous: Option<&SurfaceTable>,
) -> Result<SurfaceTable, String> {
    let root = tempfile::tempdir().unwrap();
    let mut mounts = vec![mount(&root.path().join("base"), source)];
    if let Some(overlay) = overlay {
        mounts.push(mount(&root.path().join("mod"), overlay));
    }
    let mut registry = Registry::default();
    records_native::register(&mut registry)?;
    let vfs = Vfs::new(mounts);
    let store = RecordStore::open_for_cooking(&vfs, &registry)
        .map_err(|error| error.to_string())?
        .unwrap();
    SurfaceTable::build(world, &store, &registry, assets, previous)
}

#[test]
fn shared_surface_overrides_preserve_canonical_world_and_reuse_one_prepared_recipe() {
    let canonical = Arc::new(WorldIndex::from_bytes(INDEX).unwrap());
    let source = native_only(BASE);
    let overlay = native_only(MOD);
    let base = project(&canonical, &source, None).unwrap();
    let incoming = project(&canonical, &source, Some(&overlay)).unwrap();
    let sculpture = slot(&canonical, "sculpture");
    let obelisk = slot(&canonical, "obelisk");
    let wall = slot(&canonical, "courtyard-portal-wall-west");
    let base_key = "mundus.base:0x10".parse().unwrap();
    let material = "mundus.base:0x1".parse().unwrap();
    assert_eq!(base.base_slot(&base_key), Some(sculpture));
    assert_eq!(base.material_key(sculpture, 0), Some(&material));
    assert_eq!(base.material_key(obelisk, 0), Some(&material));
    assert_eq!(
        base.changed_base_slots(&incoming, &canonical),
        [obelisk, sculpture].into_iter().collect(),
    );
    assert_eq!(
        incoming
            .base(sculpture, &canonical)
            .base_color_texture
            .as_deref(),
        Some("solar")
    );
    let view = incoming.project_world(&canonical);
    assert_eq!(
        view.base_objects[sculpture].material_at(0),
        view.base_objects[obelisk].material_at(0)
    );
    assert_eq!(view.base_objects[wall], canonical.base_objects[wall]);
    assert_eq!(
        canonical.base_objects[sculpture]
            .material_at(0)
            .base_color_texture,
        None
    );
    assert!(Arc::ptr_eq(
        &SurfaceTable::default().project_world(&canonical),
        &canonical
    ));

    let bytes = incoming.encode().unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["packages"], json!(["mundus.base"]));
    assert_eq!(body["materials"].as_array().unwrap().len(), 1);
    assert_eq!(body["recipes"].as_array().unwrap().len(), 1);
    assert_eq!(SurfaceTable::decode(&bytes, &canonical).unwrap(), incoming);
    assert_eq!(incoming.dependent_texture_slots().count(), 1);
}

#[test]
fn independent_keys_share_recipes_until_override_and_reuse_them_on_undo() {
    let world = WorldIndex::from_bytes(INDEX).unwrap();
    let sculpture = slot(&world, "sculpture");
    let obelisk = slot(&world, "obelisk");
    let mut source = native_only(BASE);
    source["ledger"]["next"] = json!("0x23");
    let rows = source["records"].as_array_mut().unwrap();
    let mut second = rows[0].clone();
    second["key"] = json!("mundus.base:0x22");
    // Implicit opaque and an explicit opaque surface are equivalent.
    second["value"].as_object_mut().unwrap().remove("alpha");
    rows.iter_mut()
        .find(|row| row["key"] == "mundus.base:0x11")
        .unwrap()["value"]["material"] = json!("mundus.base:0x22");
    rows.push(second);

    let assets = Vfs::new(vec![Mount::loose(&source_root()).unwrap()]);
    let original = project_using(&world, &source, None, &assets, None).unwrap();
    let shared = original.prepared_material(sculpture, 0).unwrap();
    assert_ne!(
        original.material_key(sculpture, 0),
        original.material_key(obelisk, 0)
    );
    assert!(Arc::ptr_eq(
        shared,
        original.prepared_material(obelisk, 0).unwrap()
    ));
    let encoded = original.encode().unwrap();
    let body: Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(body["materials"].as_array().unwrap().len(), 2);
    assert_eq!(body["recipes"].as_array().unwrap().len(), 1);
    let decoded = SurfaceTable::decode(&encoded, &world).unwrap();
    assert!(Arc::ptr_eq(
        decoded.prepared_material(sculpture, 0).unwrap(),
        decoded.prepared_material(obelisk, 0).unwrap()
    ));

    let mut overlay = native_only(MOD);
    overlay["records"][0]["value"]["alpha"] = json!({"mode": "mask", "cutoff": 0.35});
    let changed = project_using(&world, &source, Some(&overlay), &assets, Some(&original)).unwrap();
    assert_eq!(
        changed.changed_base_slots(&original, &world),
        [sculpture].into()
    );
    assert!(Arc::ptr_eq(
        shared,
        changed.prepared_material(obelisk, 0).unwrap()
    ));
    assert!(!Arc::ptr_eq(
        shared,
        changed.prepared_material(sculpture, 0).unwrap()
    ));
    assert_eq!(
        changed.base(sculpture, &world).alpha,
        BaseAlpha::Mask { cutoff: 0.35 }
    );
    assert_eq!(
        changed.base(obelisk, &world).alpha,
        original.base(obelisk, &world).alpha
    );
    let retained = Arc::clone(shared);
    drop(original);

    let undone = project_using(&world, &source, None, &assets, Some(&changed)).unwrap();
    assert!(Arc::ptr_eq(
        &retained,
        undone.prepared_material(sculpture, 0).unwrap()
    ));
    assert!(Arc::ptr_eq(
        &retained,
        undone.prepared_material(obelisk, 0).unwrap()
    ));

    let replacement = tempfile::tempdir().unwrap();
    let texture_slot = undone.dependent_texture_slots().next().unwrap();
    let texture = &world.textures[texture_slot];
    let mut bytes = assets.read(&texture.key).unwrap();
    bytes[0] ^= 0x7f;
    let path = replacement.path().join(&texture.key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    let assets = Vfs::new(vec![
        Mount::loose(&source_root()).unwrap(),
        Mount::loose(replacement.path()).unwrap(),
    ]);
    let rebuilt = project_using(&world, &source, None, &assets, Some(&undone)).unwrap();
    let replacement = rebuilt.prepared_material(sculpture, 0).unwrap();
    assert!(!Arc::ptr_eq(&retained, replacement));
    assert_eq!(retained.surface(), replacement.surface());
    assert!(Arc::ptr_eq(
        replacement,
        rebuilt.prepared_material(obelisk, 0).unwrap()
    ));
    assert_eq!(
        rebuilt.changed_base_slots(&undone, &world),
        [sculpture, obelisk].into()
    );
}

#[test]
fn removing_the_last_binding_rechecks_backing_used_by_the_inline_fallback() {
    let mut world = WorldIndex::from_bytes(INDEX).unwrap();
    let sculpture = slot(&world, "sculpture");
    let base = &mut world.base_objects[sculpture];
    base.color = [0.8, 0.6, 0.4];
    base.base_color_texture = Some("mosaic".into());
    let source = native_only(BASE);
    let assets = Vfs::new(vec![Mount::loose(&source_root()).unwrap()]);
    let original = project_using(&world, &source, None, &assets, None).unwrap();
    let (texture_slot, original_version) = original.texture_versions().next().unwrap();

    let mut unbound = source.clone();
    for row in unbound["records"].as_array_mut().unwrap() {
        if row["schema"] == records_native::BASE_OBJECT_SCHEMA {
            row["value"].as_object_mut().unwrap().remove("material");
        }
    }
    let unchanged = project_using(&world, &unbound, None, &assets, Some(&original)).unwrap();
    assert_eq!(unchanged.preview_texture_versions().count(), 0);
    assert!(
        !original
            .changed_base_slots(&unchanged, &world)
            .contains(&sculpture)
    );

    let edited = tempfile::tempdir().unwrap();
    let key = &world.textures[texture_slot].key;
    let mut bytes = assets.read(key).unwrap();
    bytes[0] ^= 0x7f;
    let path = edited.path().join(key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    let assets = Vfs::new(vec![
        Mount::loose(&source_root()).unwrap(),
        Mount::loose(edited.path()).unwrap(),
    ]);
    let changed = project_using(&world, &unbound, None, &assets, Some(&original)).unwrap();
    assert_eq!(changed.texture_versions().count(), 0);
    let updates: Vec<_> = changed.preview_texture_versions().collect();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].0, texture_slot);
    assert_ne!(updates[0].1, original_version);
    assert!(
        original
            .changed_base_slots(&changed, &world)
            .contains(&sculpture)
    );
    assert_eq!(
        original.base(sculpture, &world),
        changed.base(sculpture, &world)
    );
}

#[test]
fn an_explicit_tier_can_replace_its_surface_but_bad_texture_roles_fail_publication() {
    let canonical = WorldIndex::from_bytes(INDEX).unwrap();
    let sculpture = slot(&canonical, "sculpture");
    let mut source = native_only(BASE);
    let records = source["records"].as_array_mut().unwrap();
    records
        .iter_mut()
        .find(|row| row["key"] == "mundus.base:0x10")
        .unwrap()["value"] = json!({
        "world": "portal-lab", "legacyId": "sculpture",
        "tierNumbers": [1], "tierMaterials": ["mundus.base:0x1"]
    });
    let table = project(&canonical, &source, None).unwrap();
    let base = table.base(sculpture, &canonical);
    assert_eq!(
        base.material_at(0),
        canonical.base_objects[sculpture].material_at(0)
    );
    assert_eq!(base.material_at(1).base_color_texture, Some("mosaic"));
    assert_eq!(table.material_key(sculpture, 0), None);

    let material = source["records"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["key"] == "mundus.base:0x1")
        .unwrap();
    material["value"]["normalTexture"] = json!("mundus.base:0x20");
    let message = project(&canonical, &source, None).unwrap_err();
    assert!(message.contains("NormalXy"), "{message}");
}

#[test]
fn placement_validation_and_derived_surfaces_use_their_own_views() {
    let root = tempfile::tempdir().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let stage = root.path().join("stage");
    let write = |key: &str, bytes: &[u8]| {
        let output = stage.join(key);
        fs::create_dir_all(output.parent().unwrap())?;
        fs::write(output, bytes)
    };
    CookOptions {
        placement_pages: true,
    }
    .cook_to(
        |key| fs::read(source.join(key)),
        write,
        |key, len| {
            let bytes = fs::read(source.join(key))?;
            assert_eq!(bytes.len() as u64, len);
            write(key, &bytes)
        },
    )
    .unwrap();
    let pack = root.path().join("pack");
    mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&stage).unwrap()]), &pack).unwrap();
    let vfs = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let canonical = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let pages = PlacementPages::read(&vfs, canonical.clone(), "courtyard").unwrap();
    let page = pages.pages()[0].id;
    let placements = pages.read_page(page).unwrap();
    let effective = project(&canonical, &native_only(BASE), Some(&native_only(MOD)))
        .unwrap()
        .project_world(&canonical);
    pages.set_surface_world(&canonical, &effective).unwrap();
    assert!(Arc::ptr_eq(pages.source().1, &canonical));
    assert!(Arc::ptr_eq(pages.derived_source().1, &effective));
    assert_eq!(pages.read_page(page).unwrap(), placements);
    assert!(pages.set_surface_world(&canonical, &canonical).is_err());
}
