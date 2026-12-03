use std::{fs, path::Path, sync::Arc};

use mundus_records::{
    Operation, Registry, authoring,
    storage::{AUTHORING_KEY, OperationDocument, PackageDocument, RecordStore},
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    BaseAlpha, BaseGeometry, Primitive, SpaceScene, WorldIndex,
    records_native::{self, SurfaceTable},
};
use serde_json::{Value, json};

const INDEX: &[u8] = include_bytes!("../../../data/portal-lab/world/portal-lab/index.json");
const BASE: &str = include_str!("../../../data/portal-lab/records/package.kdl");
const MOD: &str = include_str!("../../../data/portal-lab-records-mod/records/package.kdl");

fn native_only(text: &str) -> PackageDocument {
    let mut document = authoring::parse(text).unwrap();
    let weapon = "mundus.base:0x2".parse().unwrap();
    document.records.retain(|record| record.key != weapon);
    document
}

fn mount(root: &Path, document: &PackageDocument) -> Mount {
    fs::create_dir_all(root.join("records")).unwrap();
    fs::write(root.join(AUTHORING_KEY), authoring::render(document)).unwrap();
    Mount::loose(root).unwrap()
}

fn slot(world: &WorldIndex, id: &str) -> usize {
    world
        .base_objects
        .iter()
        .position(|base| base.id == id)
        .or_else(|| {
            world
                .record_bases
                .iter()
                .position(|base| base.id == id)
                .map(|ordinal| world.base_objects.len() + ordinal)
        })
        .unwrap()
}

fn project(
    world: &WorldIndex,
    source: &PackageDocument,
    overlay: Option<&PackageDocument>,
) -> Result<SurfaceTable, String> {
    let assets = Vfs::new(vec![Mount::loose(&source_root()).unwrap()]);
    project_using(world, source, overlay, &assets, None)
}

fn source_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab")
}

fn record_mut<'a>(document: &'a mut PackageDocument, key: &str) -> &'a mut OperationDocument {
    let key = key.parse().unwrap();
    document
        .records
        .iter_mut()
        .find(|row| row.key == key)
        .unwrap()
}

fn value_mut<'a>(document: &'a mut PackageDocument, key: &str) -> &'a mut Value {
    record_mut(document, key).value.as_mut().unwrap()
}

#[test]
fn one_definition_projects_all_spatial_aliases_and_does_not_replace_the_canonical_index() {
    let mut canonical = WorldIndex::from_bytes(INDEX).unwrap();
    let key = "mundus.base:0x10".parse().unwrap();
    canonical.record_bases.push(mundus_world::RecordBase {
        id: "sculpture-alias".into(),
        definition: key,
        origin: Some("fixture alias".into()),
    });
    let canonical = Arc::new(canonical);
    let key = "mundus.base:0x10".parse().unwrap();
    let table = project(&canonical, &native_only(BASE), None).unwrap();
    let effective = table.project_world(&canonical);
    let original = slot(&effective, "sculpture");
    let alias = slot(&effective, "sculpture-alias");
    assert_eq!(table.base_slots(&key), &[original, alias]);
    assert_eq!(
        effective.base_objects[original].geometry,
        effective.base_objects[alias].geometry
    );
    assert_eq!(
        effective.base_objects[alias].origin.as_deref(),
        Some("fixture alias")
    );
    assert!(Arc::ptr_eq(
        table.prepared_material(original, 0).unwrap(),
        table.prepared_material(alias, 0).unwrap()
    ));
    assert!(
        !canonical
            .base_objects
            .iter()
            .any(|base| base.id == "sculpture")
    );
    let decoded = SurfaceTable::decode(&table.encode().unwrap(), &canonical).unwrap();
    assert_eq!(decoded.base_slots(&key), &[original, alias]);
    assert_eq!(decoded.project_world(&canonical), effective);
}

#[test]
fn alpha_projection_rejects_an_extra_field_admitted_by_its_descriptor() {
    let world = WorldIndex::from_bytes(INDEX).unwrap();
    let mut source = native_only(BASE);
    value_mut(&mut source, "mundus.base:0x1")["alpha"] = json!({"mode": "opaque", "extra": true});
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
    source: &PackageDocument,
    overlay: Option<&PackageDocument>,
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
    assert_eq!(base.base_slots(&base_key), &[sculpture]);
    assert_eq!(base.material_key(sculpture, 0), Some(&material));
    assert_eq!(base.material_key(obelisk, 0), Some(&material));
    assert_eq!(
        base.changed_base_slots(&incoming, &canonical),
        [
            obelisk,
            sculpture,
            slot(&canonical, "observatory-orrery-sun")
        ]
        .into(),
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
    assert!(
        !canonical
            .base_objects
            .iter()
            .any(|base| base.id == "sculpture")
    );

    let bytes = incoming.encode().unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["packages"], json!(["mundus.base"]));
    assert_eq!(body["materials"].as_array().unwrap().len(), 2);
    assert_eq!(body["recipes"].as_array().unwrap().len(), 2);
    assert_eq!(SurfaceTable::decode(&bytes, &canonical).unwrap(), incoming);
    assert_eq!(incoming.dependent_texture_slots().count(), 1);
}

#[test]
fn independent_keys_share_recipes_until_override_and_reuse_them_on_undo() {
    let world = WorldIndex::from_bytes(INDEX).unwrap();
    let sculpture = slot(&world, "sculpture");
    let obelisk = slot(&world, "obelisk");
    let mut source = native_only(BASE);
    let mut second = record_mut(&mut source, "mundus.base:0x1").clone();
    second.key = source.allocate_key().unwrap();
    // Implicit opaque and an explicit opaque surface are equivalent.
    second
        .value
        .as_mut()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("alpha");
    value_mut(&mut source, "mundus.base:0x11")["visual"]["material"] = json!(second.key);
    source.records.push(second);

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
    assert_eq!(body["materials"].as_array().unwrap().len(), 3);
    assert_eq!(body["recipes"].as_array().unwrap().len(), 2);
    let decoded = SurfaceTable::decode(&encoded, &world).unwrap();
    assert!(Arc::ptr_eq(
        decoded.prepared_material(sculpture, 0).unwrap(),
        decoded.prepared_material(obelisk, 0).unwrap()
    ));

    let mut overlay = native_only(MOD);
    value_mut(&mut overlay, "mundus.base:0x1")["alpha"] = json!({"mode": "mask", "cutoff": 0.35});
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
        [
            sculpture,
            obelisk,
            slot(&world, "courtyard-portal-jamb-east"),
            slot(&world, "observatory-near-column"),
        ]
        .into()
    );
}

#[test]
fn shared_texture_replacement_invalidates_inline_dependents() {
    let mut world = WorldIndex::from_bytes(INDEX).unwrap();
    let wall = slot(&world, "courtyard-portal-wall-west");
    world.base_objects[wall].base_color_texture = Some("mosaic".into());
    let source = native_only(BASE);
    let assets = Vfs::new(vec![Mount::loose(&source_root()).unwrap()]);
    let original = project_using(&world, &source, None, &assets, None).unwrap();
    let (texture_slot, original_version) = original.texture_versions().next().unwrap();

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
    let overlay = native_only(MOD);
    let changed = project_using(&world, &source, Some(&overlay), &assets, Some(&original)).unwrap();
    assert!(
        !changed
            .texture_versions()
            .any(|(slot, _)| slot == texture_slot)
    );
    let updates: Vec<_> = changed.preview_texture_versions().collect();
    let (_, version) = updates
        .iter()
        .find(|(slot, _)| *slot == texture_slot)
        .unwrap();
    assert_ne!(*version, original_version);
    assert!(
        original
            .changed_base_slots(&changed, &world)
            .contains(&wall)
    );
}

#[test]
fn an_explicit_tier_can_replace_its_surface_but_bad_texture_roles_fail_publication() {
    let canonical = WorldIndex::from_bytes(INDEX).unwrap();
    let sculpture = slot(&canonical, "sculpture");
    let mut source = native_only(BASE);
    value_mut(&mut source, "mundus.base:0x10")["visual"]["tiers"] =
        json!([{ "level": 1, "material": "mundus.base:0x23" }]);
    let table = project(&canonical, &source, None).unwrap();
    let base = table.base(sculpture, &canonical);
    assert_eq!(base.material_at(0).base_color_texture, Some("mosaic"));
    assert_eq!(base.material_at(1).base_color_texture, None);
    assert_eq!(
        table.material_key(sculpture, 0),
        Some(&"mundus.base:0x1".parse().unwrap())
    );

    let tier = json!({"level": 1, "material": "mundus.base:0x23"});
    let mut invalid = source.clone();
    for (tiers, message) in [
        (
            json!([tier.clone(), tier.clone()]),
            "distinct nonzero levels",
        ),
        (
            json!([{"level": 3, "material": "mundus.base:0x23"}]),
            "invalid material LOD",
        ),
    ] {
        value_mut(&mut invalid, "mundus.base:0x10")["visual"]["tiers"] = tiers;
        let error = project(&canonical, &invalid, None).unwrap_err();
        assert!(error.contains(message), "{error}");
    }
    let visual = &mut value_mut(&mut invalid, "mundus.base:0x10")["visual"];
    visual["geometry"] = json!({"kind": "box", "sizeMeters": [1.0, 1.0, 1.0]});
    visual["tiers"] = json!([tier]);
    let error = project(&canonical, &invalid, None).unwrap_err();
    assert!(error.contains("invalid material LOD"), "{error}");

    value_mut(&mut source, "mundus.base:0x1")["normalTexture"] = json!("mundus.base:0x20");
    let message = project(&canonical, &source, None).unwrap_err();
    assert!(message.contains("NormalXy"), "{message}");
}

#[test]
fn spatial_validation_reads_only_the_resolved_geometry() {
    let canonical = Arc::new(WorldIndex::from_bytes(INDEX).unwrap());
    let scene = SpaceScene::from_bytes(include_bytes!(
        "../../../data/portal-lab/world/portal-lab/spaces/courtyard.json"
    ))
    .unwrap();
    let mut source = native_only(BASE);
    let original = project(&canonical, &source, None).unwrap();
    original
        .project_world(&canonical)
        .check_scene(&scene)
        .unwrap();
    let sculpture = slot(&canonical, "sculpture");
    value_mut(&mut source, "mundus.base:0x10")["visual"]["geometry"] =
        json!({"kind": "sphere", "radiusMeters": 100.0});
    let changed = project(&canonical, &source, None).unwrap();
    assert_eq!(
        original.changed_geometry_base_slots(&changed),
        [sculpture].into()
    );
    let resolved = changed.project_world(&canonical);
    assert_eq!(
        resolved.base_objects[sculpture].geometry,
        BaseGeometry::Primitive {
            primitive: Primitive::Sphere { radius: 100.0 },
        }
    );
    assert!(resolved.check_scene(&scene).is_err());
}

#[test]
fn validates_geometry_variants_before_accepting_native_projection() {
    let world = WorldIndex::from_bytes(INDEX).unwrap();
    let sculpture = slot(&world, "sculpture");
    let mut source = native_only(BASE);
    value_mut(&mut source, "mundus.base:0x10")["visual"]["geometry"] =
        json!({"kind": "cylinder", "radiusMeters": 0.3, "heightMeters": 1.1});
    let table = project(&world, &source, None).unwrap();
    assert_eq!(
        table.base(sculpture, &world).geometry,
        BaseGeometry::Primitive {
            primitive: Primitive::Cylinder {
                radius: 0.3,
                height: 1.1
            },
        }
    );
    for (geometry, reason) in [
        (
            json!({"kind": "sphere", "radiusMeters": 0.0}),
            "finite and positive",
        ),
        (
            json!({"kind": "box", "radiusMeters": 1.0, "sizeMeters": [1.0, 1.0, 1.0]}),
            "unexpected field radiusMeters",
        ),
        (
            json!({"kind": "cylinder", "radiusMeters": 1.0}),
            "missing field heightMeters",
        ),
        (
            json!({"kind": "mesh", "mesh": "no-such.mesh"}),
            "no mesh descriptor",
        ),
    ] {
        value_mut(&mut source, "mundus.base:0x10")["visual"]["geometry"] = geometry;
        let error = project(&world, &source, None).unwrap_err();
        assert!(
            error.contains(reason) && error.contains("mundus.base:0x10"),
            "{error}"
        );
    }
}

#[test]
fn mesh_backing_fingerprint_changes_geometry_without_changing_definition() {
    let world = WorldIndex::from_bytes(INDEX).unwrap();
    let source = native_only(BASE);
    let original = project(&world, &source, None).unwrap();
    let mesh = world
        .meshes
        .iter()
        .find(|mesh| mesh.id == "sculpture")
        .unwrap();
    let edited = tempfile::tempdir().unwrap();
    let path = edited.path().join(&mesh.key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut bytes = fs::read(source_root().join(&mesh.key)).unwrap();
    bytes[0] ^= 0x01;
    fs::write(&path, &bytes).unwrap();
    let assets = Vfs::new(vec![
        Mount::loose(&source_root()).unwrap(),
        Mount::loose(edited.path()).unwrap(),
    ]);
    let touched = project_using(&world, &source, None, &assets, Some(&original)).unwrap();
    let sculpture = slot(&world, "sculpture");
    assert_eq!(
        original.base(sculpture, &world),
        touched.base(sculpture, &world)
    );
    assert_eq!(
        original.changed_geometry_base_slots(&touched),
        [sculpture].into()
    );

    fs::write(&path, &bytes[1..]).unwrap();
    let error = project_using(&world, &source, None, &assets, None).unwrap_err();
    assert!(
        error.contains(&format!(
            "{}: expected {} mesh payload bytes, found {}",
            mesh.key,
            bytes.len(),
            bytes.len() - 1
        )),
        "{error}"
    );
}

#[test]
fn rejects_object_tombstones_and_damaged_prepared_geometry() {
    let world = WorldIndex::from_bytes(INDEX).unwrap();
    let source = native_only(BASE);
    let table = project(&world, &source, None).unwrap();
    let mut damaged: Value = serde_json::from_slice(&table.encode().unwrap()).unwrap();
    damaged["meshes"] = json!([]);
    let bytes = serde_json::to_vec(&damaged).unwrap();
    assert!(
        SurfaceTable::decode(&bytes, &world)
            .unwrap_err()
            .contains("missing prepared mesh version")
    );

    let mut overlay = native_only(MOD);
    overlay.records.push(OperationDocument {
        key: "mundus.base:0x10".parse().unwrap(),
        schema: records_native::BASE_OBJECT_SCHEMA.parse().unwrap(),
        version: 2,
        op: Operation::Remove,
        editor_id: None,
        value: None,
    });
    let error = project(&world, &source, Some(&overlay)).unwrap_err();
    assert!(
        error.contains("ObjectDefinition removed") && error.contains("mundus.base:0x10"),
        "{error}"
    );
}

#[test]
fn rejects_object_links_to_other_types_and_removed_materials() {
    let mut world = WorldIndex::from_bytes(INDEX).unwrap();
    let source = native_only(BASE);
    let mut bad = world.clone();
    bad.record_bases[0].definition = "mundus.base:0x1".parse().unwrap();
    let error = project(&bad, &source, None).unwrap_err();
    assert!(
        error.contains("mundus.base:0x1") && error.contains("mundus.native.base-object"),
        "{error}"
    );

    let mut overlay = native_only(MOD);
    let record = record_mut(&mut overlay, "mundus.base:0x1");
    record.op = Operation::Remove;
    record.value = None;
    let error = project(&world, &source, Some(&overlay)).unwrap_err();
    assert!(error.contains("targets removed mundus.base:0x1"), "{error}");

    world.record_bases[0].definition = "mundus.base:0x99".parse().unwrap();
    let error = project(&world, &source, None).unwrap_err();
    assert!(
        error.contains("mundus.base:0x99") && error.contains("ObjectDefinition is missing"),
        "{error}"
    );
}
