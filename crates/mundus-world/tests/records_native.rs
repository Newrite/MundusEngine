use std::{fs, path::Path, sync::Arc};

use mundus_records::{
    Operation, Registry, authoring,
    storage::{AUTHORING_KEY, OperationDocument, PackageDocument, RecordStore},
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    BaseAlpha, BaseGeometry, NativeWorld, Primitive, SpaceScene, TextureFormat, WorldIndex,
    records_native::{
        self, CatalogInputs, NativeCatalog, PreparedModel, PreparedModelSlot, ResourceBindings,
    },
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
        .record_bases
        .iter()
        .position(|base| base.id == id)
        .unwrap()
}

fn project(
    world: &WorldIndex,
    source: &PackageDocument,
    overlay: Option<&PackageDocument>,
) -> Result<NativeCatalog, String> {
    let assets = Vfs::new(vec![Mount::loose(&source_root()).unwrap()]);
    project_using(world, source, overlay, &assets, None)
}

fn source_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab")
}

#[test]
fn terrain_only_material_is_a_checked_prepared_catalogue_root() {
    let temp = tempfile::tempdir().unwrap();
    let mut source = native_only(BASE);
    let key = source.allocate_key().unwrap();
    source.records.push(OperationDocument {
        key: key.clone(),
        schema: records_native::MATERIAL_SCHEMA.parse().unwrap(),
        version: 1,
        editor_id: None,
        op: Operation::Put,
        value: Some(json!({"color": [0.2, 0.4, 0.8]})),
    });
    let vfs = Vfs::new(vec![mount(temp.path(), &source)]);
    let mut registry = Registry::new();
    records_native::register(&mut registry).unwrap();
    let store = RecordStore::open_for_cooking(&vfs, &registry)
        .unwrap()
        .unwrap();
    let mut world = WorldIndex::from_bytes(INDEX).unwrap();
    world.record_bases.clear();
    let resources = ResourceBindings {
        terrain_materials: [key.clone()].into_iter().collect(),
        ..ResourceBindings::default()
    };
    let inputs = CatalogInputs::resolve_with_resources(&world, &store, &resources).unwrap();
    let catalog = inputs.build(&vfs, None).unwrap();
    let recipe = catalog.terrain_material(&key).unwrap();
    assert_eq!(catalog.bases().len(), 0);
    assert_eq!(recipe.surface().color, [0.2, 0.4, 0.8]);
    let round_trip = NativeCatalog::decode(&catalog.encode().unwrap(), &world).unwrap();
    assert_eq!(catalog, round_trip);
    let packed = inputs.encode_product(&catalog).unwrap();
    assert_eq!(catalog, inputs.decode_product(&vfs, &packed).unwrap());
    let mut stale: Value = serde_json::from_slice(&packed).unwrap();
    stale["recipes"][0]["color"] = json!([0.1, 0.4, 0.8]);
    let error = inputs
        .decode_product(&vfs, &serde_json::to_vec(&stale).unwrap())
        .unwrap_err();
    assert!(error.contains("terrain material colors differ"), "{error}");

    let unsupported = ResourceBindings {
        terrain_materials: ["mundus.base:0x1".parse().unwrap()].into_iter().collect(),
        ..ResourceBindings::default()
    };
    let error = CatalogInputs::resolve_with_resources(&world, &store, &unsupported)
        .err()
        .unwrap();
    assert!(error.contains("opaque untextured color"), "{error}");
}

#[test]
fn portal_lab_spatial_definitions_preserve_authoring_geometry() {
    use mundus_records::{mrec, parse_schemas};
    use mundus_world::records_native::spatial::SpatialDefinitions;

    let core = PackageDocument::empty("mundus.core".parse().unwrap());
    let source = native_only(BASE);
    let schemas = parse_schemas(
        &core.id,
        include_str!("../../../data/portal-lab/schemas/core.kdl"),
    )
    .unwrap();
    let imports = schemas
        .iter()
        .map(|schema| schema.import())
        .collect::<Vec<_>>();
    let mut registry = Registry::new();
    records_native::register(&mut registry).unwrap();
    let store = RecordStore::from_packed(vec![
        (
            "Core".into(),
            mrec::encode(&core, &schemas, &[], &registry).unwrap(),
        ),
        (
            "Game".into(),
            mrec::encode(&source, &[], &imports, &registry).unwrap(),
        ),
    ])
    .unwrap();
    let spatial = SpatialDefinitions::read(&store).unwrap();
    let header = WorldIndex::from_bytes(INDEX).unwrap();
    let world = &spatial.worlds[&"mundus.base:0xa0".parse().unwrap()];
    assert_eq!(world.id, header.id);
    assert_eq!(world.header, mundus_world::WORLD_INDEX_KEY);
    assert_eq!(world.start_pose, header.spawn.pose);
    assert_eq!(spatial.spaces[&world.start_space].id, header.spawn.space);
    for (key, source) in [
        ("mundus.base:0xa1", &header.spaces[0]),
        ("mundus.base:0xa2", &header.spaces[1]),
    ] {
        let space = &spatial.spaces[&key.parse().unwrap()];
        assert_eq!(space.id, source.id);
        assert_eq!(space.scene.as_deref(), Some(source.scene.as_str()));
        assert_eq!(space.bounds, source.bounds);
        let scene =
            SpaceScene::from_bytes(&fs::read(source_root().join(&source.scene)).unwrap()).unwrap();
        assert_eq!(spatial.environments[&space.environment].sun, scene.sun);
    }
    let portal = &spatial.portals[&"mundus.base:0xa3".parse().unwrap()];
    let expected = &header.portals[0];
    assert_eq!(portal.a.pose, expected.a.pose);
    assert_eq!(portal.b.pose, expected.b.pose);
    assert_eq!(portal.half_size, expected.half_size);
    assert_eq!(portal.frame_half_size, expected.frame_half_size);
}

#[test]
fn spatial_projection_rejects_a_portal_frame_outside_its_endpoint_space() {
    use mundus_world::records_native::spatial::SpatialDefinitions;

    let temp = tempfile::tempdir().unwrap();
    let mut source = native_only(BASE);
    value_mut(&mut source, "mundus.base:0xa3")["frameHalfSize"] = json!([25, 30]);
    let reader = Vfs::new(vec![mount(temp.path(), &source)]);
    let mut registry = Registry::new();
    records_native::register(&mut registry).unwrap();
    let store = RecordStore::open_for_cooking(&reader, &registry)
        .unwrap()
        .unwrap();
    let error = SpatialDefinitions::read(&store).err().unwrap().to_string();
    assert!(
        error.contains("mundus.base:0xa3") && error.contains("outside space"),
        "{error}"
    );
}

#[test]
fn origin_reserves_public_resource_path_across_puts_and_tombstones() {
    let origin = r#"package "origin" version=1 release=1 next="0x2" {
        requires "mundus.core" 1
        put "origin:0x1" "mundus.native.model" version=1 {
            field "payload" "private/first.glb"
            field "publicPath" "models/original.glb"
        }
    }"#;
    let test = |ops: &str| {
        let overlay = format!(
            r#"package "overlay" version=1 release=1 next="0x2" {{
            requires "origin" 1
            requires "mundus.core" 1
            {ops}
        }}"#
        );
        let tmp = tempfile::tempdir().unwrap();
        let vfs = Vfs::new(vec![
            mount(
                &tmp.path().join("source"),
                &authoring::parse(origin).unwrap(),
            ),
            mount(
                &tmp.path().join("overlay"),
                &authoring::parse(&overlay).unwrap(),
            ),
        ]);
        let mut registry = Registry::new();
        records_native::register(&mut registry).unwrap();
        let store = RecordStore::open_for_cooking(&vfs, &registry)
            .unwrap()
            .unwrap();
        records_native::resource_definitions(&store)
    };
    let replacement = r#"put "origin:0x1" "mundus.native.model" version=1 {
        field "payload" "private/second.glb"
        field "publicPath" "models/original.glb"
    }"#;
    assert!(test(replacement).is_ok());
    let changed = replacement.replace("models/original.glb", "models/renamed.glb");
    let error = test(&changed).err().unwrap();
    assert!(
        error.contains(
            r#"public path changed between "models/renamed.glb" and "models/original.glb" (provided by overlay and origin, respectively)"#
        ),
        "{error}"
    );
    let conflicting = r#"remove "origin:0x1" "mundus.native.model" version=1
        put "overlay:0x1" "mundus.native.model" version=1 {
            field "payload" "models/original.glb"
        }"#;
    assert!(
        test(conflicting)
            .err()
            .unwrap()
            .contains("registered by both")
    );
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
    let original = slot(&canonical, "sculpture");
    let alias = slot(&canonical, "sculpture-alias");
    assert_eq!(table.base_slots(&key), &[original, alias]);
    assert_eq!(
        table.base(original).unwrap().geometry,
        table.base(alias).unwrap().geometry
    );
    assert_eq!(
        table.base(alias).unwrap().origin.as_deref(),
        Some("fixture alias")
    );
    assert!(Arc::ptr_eq(
        table.prepared_material(original, 0).unwrap(),
        table.prepared_material(alias, 0).unwrap()
    ));
    let decoded = NativeCatalog::decode(&table.encode().unwrap(), &canonical).unwrap();
    assert_eq!(decoded.base_slots(&key), &[original, alias]);
    assert_eq!(decoded, table);
    decoded.check_world(&canonical).unwrap();
}

#[test]
fn named_model_parts_share_one_spatial_alias_and_only_the_selected_surface_changes() {
    let mut world = WorldIndex::from_bytes(INDEX).unwrap();
    let reflectance = "textures/model-reflectance.rgba8";
    world.textures.push(mundus_world::TextureAsset {
        id: "model-reflectance".into(),
        key: reflectance.into(),
        width: 1,
        height: 1,
        format: TextureFormat::MetallicRoughness,
    });
    let mut source = native_only(BASE);
    let bark = world
        .meshes
        .iter()
        .find(|mesh| mesh.id == "obelisk")
        .unwrap();
    let stone = world
        .meshes
        .iter()
        .find(|mesh| mesh.id == "sculpture")
        .unwrap();
    let model = source.allocate_key().unwrap();
    source.records.push(OperationDocument {
        key: model.clone(),
        schema: records_native::MODEL_SCHEMA.parse().unwrap(),
        version: 1,
        op: Operation::Put,
        editor_id: None,
        value: Some(json!({"payload": "models/sculpture.glb"})),
    });
    let visual = &mut value_mut(&mut source, "mundus.base:0x10")["visual"];
    *visual = json!({
        "geometry": {"kind": "model", "model": model},
        "baseColorOverrides": [{"slot": "stone", "texture": "mundus.base:0x21"}],
    });
    let mosaic = world
        .textures
        .iter()
        .find(|asset| asset.id == "mosaic")
        .unwrap();
    let mut resources = ResourceBindings::default();
    resources.models.insert(
        model,
        PreparedModel {
            bounds: bark.bounds.union(stone.bounds),
            slots: vec![
                PreparedModelSlot {
                    mesh: bark.key.clone(),
                    slot: Some("bark".into()),
                    color: [0.5, 0.3, 0.2],
                    alpha: BaseAlpha::Opaque {},
                    base_color_texture: Some(mosaic.key.clone()),
                    metallic_roughness_texture: None,
                },
                PreparedModelSlot {
                    mesh: stone.key.clone(),
                    slot: Some("stone".into()),
                    color: [0.2, 0.4, 0.8],
                    alpha: BaseAlpha::Mask { cutoff: 0.5 },
                    base_color_texture: Some(mosaic.key.clone()),
                    metallic_roughness_texture: Some(reflectance.into()),
                },
            ],
        },
    );
    let root = tempfile::tempdir().unwrap();
    let records = Vfs::new(vec![mount(root.path(), &source)]);
    let mut registry = Registry::new();
    records_native::register(&mut registry).unwrap();
    let store = RecordStore::open_for_cooking(&records, &registry)
        .unwrap()
        .unwrap();
    fs::create_dir(root.path().join("textures")).unwrap();
    fs::write(root.path().join(reflectance), [255, 51, 153, 255]).unwrap();
    let assets = Vfs::new(vec![
        Mount::loose(&source_root()).unwrap(),
        Mount::loose(root.path()).unwrap(),
    ]);
    let inputs = CatalogInputs::resolve_with_resources(&world, &store, &resources).unwrap();
    let catalog = inputs.build(&assets, None).unwrap();
    let sculpture = slot(&world, "sculpture");
    let surface = catalog
        .prepared_part_material(sculpture, 1, 0)
        .unwrap()
        .surface();
    assert_eq!(surface.color, [0.2, 0.4, 0.8]);
    assert_eq!(surface.alpha, BaseAlpha::Mask { cutoff: 0.5 });
    assert_eq!(surface.base_color_texture.as_deref(), Some("solar"));
    assert_eq!(
        surface.metallic_roughness_texture.as_deref(),
        Some("model-reflectance"),
    );
    assert!(catalog.material_key(sculpture, 0).is_none());
    assert!(matches!(
        &catalog.base(sculpture).unwrap().geometry,
        BaseGeometry::MeshParts { meshes, bounds }
            if meshes == &["obelisk", "sculpture"] && *bounds == bark.bounds.union(stone.bounds)
    ));
    assert_eq!(
        NativeCatalog::decode(&catalog.encode().unwrap(), &world).unwrap(),
        catalog,
    );
    let archived = inputs.encode_product(&catalog).unwrap();
    assert_eq!(inputs.decode_product(&assets, &archived).unwrap(), catalog);
    let mut broken: Value = serde_json::from_slice(&archived).unwrap();
    let parts = broken["objects"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find_map(|object| {
            object["parts"]
                .as_array_mut()
                .filter(|parts| parts.len() == 2)
        })
        .unwrap();
    parts[1]["name"] = parts[0]["name"].clone();
    let error = inputs
        .decode_product(&assets, &serde_json::to_vec(&broken).unwrap())
        .unwrap_err();
    assert!(
        error.contains("does not belong") || error.contains("unique named slots"),
        "{error}"
    );
    broken["version"] = json!(6);
    let error = inputs
        .decode_product(&assets, &serde_json::to_vec(&broken).unwrap())
        .unwrap_err();
    assert!(
        error.contains("unsupported prepared native definition version 6"),
        "{error}"
    );
    let alias = NativeWorld::new(Arc::new(world.clone()), Arc::new(catalog)).unwrap();
    assert_eq!(alias.draw_slot_name(sculpture, 0), Some("bark"));
    assert_eq!(alias.draw_slot_name(sculpture, 1), Some("stone"));
    let draws = alias.draw_parts(sculpture);
    assert_eq!(draws.len(), 2);
    assert_eq!(draws[0].base_color_texture.as_deref(), Some("mosaic"));
    assert_eq!(draws[1].base_color_texture.as_deref(), Some("solar"));
    assert!(draws.iter().all(|draw| draw.id == "sculpture"));

    value_mut(&mut source, "mundus.base:0x10")["visual"]["baseColorOverrides"][0]["texture"] =
        json!("mundus.base:0x20");
    let changed_records = Vfs::new(vec![mount(root.path(), &source)]);
    let changed_store = RecordStore::open_for_cooking(&changed_records, &registry)
        .unwrap()
        .unwrap();
    let changed = CatalogInputs::resolve_with_resources(&world, &changed_store, &resources)
        .unwrap()
        .build(&assets, Some(alias.catalog()))
        .unwrap();
    let same_part = |index| {
        Arc::ptr_eq(
            alias
                .catalog()
                .prepared_part_material(sculpture, index, 0)
                .unwrap(),
            changed.prepared_part_material(sculpture, index, 0).unwrap(),
        )
    };
    assert!(same_part(0));
    assert!(!same_part(1));
    assert_eq!(
        changed.changed_base_slots(alias.catalog()),
        [sculpture].into()
    );
    assert!(
        changed
            .changed_geometry_base_slots(alias.catalog())
            .is_empty()
    );

    resources.models.values_mut().next().unwrap().slots[1].slot = Some("different".into());
    let error = CatalogInputs::resolve_with_resources(&world, &store, &resources)
        .err()
        .unwrap();
    assert!(error.contains("has no material slot \"stone\""), "{error}");

    let stone = &mut resources.models.values_mut().next().unwrap().slots[1];
    stone.slot = Some("stone".into());
    stone.base_color_texture = None;
    let error = CatalogInputs::resolve_with_resources(&world, &store, &resources)
        .err()
        .unwrap();
    assert!(
        error.contains("lacks baseColor in slot \"stone\""),
        "{error}"
    );

    resources.models.values_mut().next().unwrap().slots[1].slot = Some("bark".into());
    let error = CatalogInputs::resolve_with_resources(&world, &store, &resources)
        .err()
        .unwrap();
    assert!(error.contains("unique, ordered material slots"), "{error}");
}

#[test]
fn v3_object_definition_is_rejected_by_the_current_core_schema() {
    let world = WorldIndex::from_bytes(INDEX).unwrap();
    let mut source = native_only(BASE);
    record_mut(&mut source, "mundus.base:0x10").version = 3;
    let error = project(&world, &source, None).unwrap_err();
    assert!(
        error.contains(
            "unsupported schema mundus.native.base-object version 3; available version is 4"
        ),
        "{error}"
    );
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
    let error = NativeCatalog::build(&world, &store, &assets, None).unwrap_err();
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
    previous: Option<&NativeCatalog>,
) -> Result<NativeCatalog, String> {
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
    NativeCatalog::build(world, &store, assets, previous)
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
        base.changed_base_slots(&incoming),
        [obelisk, sculpture].into(),
    );
    let stone = incoming.base(sculpture).unwrap();
    assert_eq!(stone.base_color_texture.as_deref(), Some("solar"));
    assert_eq!(
        stone.material_at(0),
        incoming.base(obelisk).unwrap().material_at(0)
    );
    assert_eq!(base.base(wall), incoming.base(wall));
    assert!(Arc::ptr_eq(
        incoming.prepared_material(sculpture, 0).unwrap(),
        incoming.prepared_material(obelisk, 0).unwrap()
    ));
    let bytes = incoming.encode().unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["version"], 8);
    assert_eq!(NativeCatalog::decode(&bytes, &canonical).unwrap(), incoming);
    assert_eq!(incoming.texture_versions().count(), 2);
}

#[test]
fn independent_keys_share_recipes_until_override_and_reuse_them_on_undo() {
    let world = WorldIndex::from_bytes(INDEX).unwrap();
    let sculpture = slot(&world, "sculpture");
    let obelisk = slot(&world, "obelisk");
    let mut source = native_only(BASE);
    let baseline: Value =
        serde_json::from_slice(&project(&world, &source, None).unwrap().encode().unwrap()).unwrap();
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
    assert_eq!(
        body["materials"].as_array().unwrap().len(),
        baseline["materials"].as_array().unwrap().len() + 1
    );
    assert_eq!(
        body["recipes"].as_array().unwrap().len(),
        baseline["recipes"].as_array().unwrap().len()
    );
    let decoded = NativeCatalog::decode(&encoded, &world).unwrap();
    assert!(Arc::ptr_eq(
        decoded.prepared_material(sculpture, 0).unwrap(),
        decoded.prepared_material(obelisk, 0).unwrap()
    ));

    let mut overlay = native_only(MOD);
    value_mut(&mut overlay, "mundus.base:0x1")["alpha"] = json!({"mode": "mask", "cutoff": 0.35});
    let changed = project_using(&world, &source, Some(&overlay), &assets, Some(&original)).unwrap();
    assert_eq!(changed.changed_base_slots(&original), [sculpture].into());
    assert!(Arc::ptr_eq(
        shared,
        changed.prepared_material(obelisk, 0).unwrap()
    ));
    assert!(!Arc::ptr_eq(
        shared,
        changed.prepared_material(sculpture, 0).unwrap()
    ));
    assert_eq!(
        changed.base(sculpture).unwrap().alpha,
        BaseAlpha::Mask { cutoff: 0.35 }
    );
    assert_eq!(
        changed.base(obelisk).unwrap().alpha,
        original.base(obelisk).unwrap().alpha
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
    let texture_slot = world
        .textures
        .iter()
        .position(|texture| texture.id == "mosaic")
        .unwrap();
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
        rebuilt.changed_base_slots(&undone),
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
fn texture_binding_uses_a_vfs_address_and_checks_the_descriptor_format() {
    let mut world = WorldIndex::from_bytes(INDEX).unwrap();
    let mut source = native_only(BASE);
    let sculpture = slot(&world, "sculpture");
    let mosaic = world
        .textures
        .iter_mut()
        .find(|texture| texture.id == "mosaic")
        .unwrap();
    mosaic.id = "renamed-local-mosaic".into();
    let original = project(&world, &source, None).unwrap();
    assert_eq!(
        original
            .base(sculpture)
            .unwrap()
            .base_color_texture
            .as_deref(),
        Some("renamed-local-mosaic")
    );

    world
        .textures
        .iter_mut()
        .find(|texture| texture.id == "renamed-local-mosaic")
        .unwrap()
        .format = TextureFormat::MetallicRoughness;
    let error = project(&world, &source, None).unwrap_err();
    assert!(
        error.contains("layout format") && error.contains("BaseColorSrgb"),
        "{error}"
    );

    let image = value_mut(&mut source, "mundus.base:0x20")["image"]
        .as_str()
        .unwrap()
        .to_owned();
    value_mut(&mut source, &image)["payload"] = json!("textures/not-listed.rgba8");
    let error = project(&world, &source, None).unwrap_err();
    assert!(
        error.contains("no texture descriptor") && error.contains("not-listed.rgba8"),
        "{error}"
    );
}

#[test]
fn the_native_receipt_follows_visual_values_and_ignores_game_components() {
    let world = WorldIndex::from_bytes(INDEX).unwrap();
    let mut registry = Registry::new();
    records_native::register(&mut registry).unwrap();
    let owner = "mundus.core".parse().unwrap();
    let notes = r#"
component "acceptance.native.note" 1 {
    applies-to "mundus.native.base-object"
    field 1 "annotation" "text"
}
"#;
    for descriptor in mundus_records::parse_schemas(&owner, notes).unwrap() {
        registry.register(descriptor).unwrap();
    }
    let fingerprint = |source: &PackageDocument| {
        let root = tempfile::tempdir().unwrap();
        let records = Vfs::new(vec![mount(root.path(), source)]);
        let store = RecordStore::open_for_cooking(&records, &registry)
            .unwrap()
            .unwrap();
        CatalogInputs::resolve(&world, &store)
            .unwrap()
            .fingerprint()
            .unwrap()
    };
    let mut source = native_only(BASE);
    let baseline = fingerprint(&source);
    value_mut(&mut source, "mundus.base:0x10")["$components"] =
        json!({"acceptance.native.note": {"annotation": "game metadata"}});
    assert_eq!(fingerprint(&source), baseline);

    value_mut(&mut source, "mundus.base:0x1")["color"] = json!([0.1, 0.6, 0.4]);
    assert_ne!(fingerprint(&source), baseline);
}

#[test]
fn an_explicit_tier_can_replace_its_surface_but_bad_texture_roles_fail_publication() {
    let canonical = WorldIndex::from_bytes(INDEX).unwrap();
    let sculpture = slot(&canonical, "sculpture");
    let mut source = native_only(BASE);
    value_mut(&mut source, "mundus.base:0x10")["visual"]["tiers"] =
        json!([{ "level": 1, "material": "mundus.base:0x23" }]);
    let table = project(&canonical, &source, None).unwrap();
    let base = table.base(sculpture).unwrap();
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
    let native = NativeWorld::new(canonical.clone(), Arc::new(original)).unwrap();
    let courtyard = native.space("courtyard").unwrap();
    native.check_scene(courtyard, &scene).unwrap();
    let sculpture = slot(&canonical, "sculpture");
    value_mut(&mut source, "mundus.base:0x10")["visual"]["geometry"] =
        json!({"kind": "sphere", "radiusMeters": 100.0});
    let changed = project(&canonical, &source, None).unwrap();
    assert_eq!(
        native.catalog().changed_geometry_base_slots(&changed),
        [sculpture].into()
    );
    let resolved = NativeWorld::new(canonical, Arc::new(changed)).unwrap();
    assert_eq!(
        resolved.bases()[sculpture].geometry,
        BaseGeometry::Primitive {
            primitive: Primitive::Sphere { radius: 100.0 },
        }
    );
    assert!(resolved.check_scene(courtyard, &scene).is_err());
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
        table.base(sculpture).unwrap().geometry,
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
    assert_eq!(original.base(sculpture), touched.base(sculpture));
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
        NativeCatalog::decode(&bytes, &world)
            .unwrap_err()
            .contains("missing prepared mesh version")
    );

    let mut overlay = native_only(MOD);
    overlay.records.push(OperationDocument {
        key: "mundus.base:0x10".parse().unwrap(),
        schema: records_native::BASE_OBJECT_SCHEMA.parse().unwrap(),
        version: 4,
        op: Operation::Remove,
        editor_id: None,
        value: None,
    });
    let error = project(&world, &source, Some(&overlay)).unwrap_err();
    assert!(
        error.contains("ObjectDefinition was removed") && error.contains("mundus.base:0x10"),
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

    let missing = source.clone().allocate_key().unwrap();
    world.record_bases[0].definition = missing.clone();
    let error = project(&world, &source, None)
        .err()
        .expect("an unissued definition must reject preparation");
    assert!(
        error.contains(&missing.to_string()) && error.contains("ObjectDefinition is missing"),
        "{error}"
    );
}
