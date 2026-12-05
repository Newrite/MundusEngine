use std::{fs, path::Path};

use mundus_records::{
    Operation, RecordKey,
    storage::{AUTHORING_KEY, OperationDocument, PackageDocument},
};
use mundus_vfs::Mount;
use serde_json::{Value, json};

use super::*;
use mundus_world::{NativeWorld, WORLD_INDEX_KEY};

const WORLD_KEY: &str = "mundus.base:0xa0";
const BASE_ROOM: &str = "mundus.base:0xa1";

#[test]
fn selected_world_uses_its_own_header_and_keeps_other_space_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let mut package = PackageDocument::empty("test.alternate".parse().unwrap());
    package.requires.insert("mundus.core".parse().unwrap(), 1);
    let world = package.allocate_key().unwrap();
    let environment = put(&mut package, "space-environment", json!({}));
    let space = put(
        &mut package,
        "space",
        json!({
            "world":world, "id":"courtyard", "bounds":{"min":[-8., -1., -8.], "max":[8., 6., 8.]},
            "environment":environment,
        }),
    );
    let header_key = "alternate/index.json";
    package.records.push(OperationDocument {
        key: world.clone(),
        schema: "mundus.native.world".parse().unwrap(),
        version: 1,
        editor_id: None,
        op: Operation::Put,
        value: Some(json!({
            "id":"alternate", "header":header_key, "startSpace":space,
            "startPose":{"translation":[0., 1., 0.], "rotation":[0., 0., 0., 1.]},
        })),
    });
    let mut header =
        WorldIndex::from_bytes(&fs::read(base.join(WORLD_INDEX_KEY)).unwrap()).unwrap();
    header.id = "alternate".into();
    for (key, bytes) in [
        (header_key, serde_json::to_vec(&header).unwrap()),
        (
            AUTHORING_KEY,
            mundus_records::authoring::render(&package).into_bytes(),
        ),
    ] {
        let target = temp.path().join(key);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, bytes).unwrap();
    }
    let assets = Vfs::new(vec![
        Mount::loose(&base).unwrap(),
        Mount::loose(temp.path()).unwrap(),
    ]);
    let owners = BTreeMap::from([("mundus.base".parse().unwrap(), 0..1), (package.id, 1..2)]);
    let store = RecordStore::open_for_cooking(&assets, &crate::records::registry().unwrap())
        .unwrap()
        .unwrap();
    let world: WorldKey = world.into();
    let graph = project(
        &assets,
        &owners,
        &store,
        &world,
        &EffectivePlacements::default(),
        4 << 20,
    )
    .unwrap();
    assert_eq!(graph.bindings.source_key(), Some(header_key));
    assert_eq!(graph.bindings.source_mount(), Some(1));
    assert_eq!(graph.header.id, "alternate");
    let space: SpaceKey = space.into();
    assert_eq!(
        graph.bindings.space_key(&graph.header.spawn.space),
        Some(&space)
    );
    assert_eq!(graph.bindings.space_world(&space), Some(&world));
    let foreign = BASE_ROOM.parse().unwrap();
    assert_eq!(
        graph.bindings.space_world(&foreign),
        Some(&WORLD_KEY.parse().unwrap())
    );
    assert!(graph.bindings.room_for(&foreign).is_none());
    assert!(graph.header.portals.is_empty());
}

#[test]
fn package_room_and_portal_keep_independent_identity_on_label_collision() {
    let temp = tempfile::tempdir().unwrap();
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let addon = temp.path();
    let mut package = PackageDocument::empty("test.interior".parse().unwrap());
    package.requires.insert("mundus.core".parse().unwrap(), 1);
    package.requires.insert("mundus.base".parse().unwrap(), 1);
    let environment = put(
        &mut package,
        "space-environment",
        json!({
            "sun": {
                "direction":[0.0, -1.0, 0.0], "color":[0.8, 0.7, 0.6],
                "illuminance":800.0, "shadows":false, "shadowDistance":10.0,
            },
        }),
    );
    let space = put(
        &mut package,
        "space",
        json!({
            "world":WORLD_KEY, "id":"courtyard", "bounds":{"min":[-8., -1., -8.], "max":[8., 6., 8.]},
            "environment":environment,
        }),
    );
    let portal = put(
        &mut package,
        "portal",
        json!({
            "id":"courtyard-observatory",
            "a": { "space":BASE_ROOM, "pose":{"translation":[5., 1.65, 5.], "rotation":[0., 0., 0., 1.]} },
            "b": { "space":space, "pose":{"translation":[0., 1.65, 0.], "rotation":[0., 0., 0., 1.]} },
            "frameHalfSize":[1.25, 1.65], "halfSize":[1.25, 1.65], "priority":5,
        }),
    );
    let write = |path: &str, bytes: &[u8]| {
        let file = addon.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    };
    write(
        AUTHORING_KEY,
        mundus_records::authoring::render(&package).as_bytes(),
    );
    // A mod's unrelated payload at the exact same path must not supply the World header.
    write(WORLD_INDEX_KEY, b"wrong package header");
    let assets = Vfs::new(vec![
        Mount::loose(&base).unwrap(),
        Mount::loose(addon).unwrap(),
    ]);
    let owners = BTreeMap::from([
        ("mundus.base".parse().unwrap(), 0..1),
        (package.id.clone(), 1..2),
    ]);
    let registry = crate::records::registry().unwrap();
    let open = || {
        RecordStore::open_for_cooking(&assets, &registry)
            .unwrap()
            .unwrap()
    };
    let effective = project(
        &assets,
        &owners,
        &open(),
        &WORLD_KEY.parse().unwrap(),
        &EffectivePlacements::default(),
        4 << 20,
    )
    .unwrap();
    let space: SpaceKey = space.into();
    let portal: PortalKey = portal.into();
    let room = effective.bindings.room_for(&space).unwrap();
    assert_ne!(room, "courtyard");
    assert_eq!(effective.bindings.space_key(room), Some(&space));
    assert_eq!(effective.bindings.source_mount(), Some(0));
    assert_eq!(effective.header.spaces.len(), 3);
    assert_eq!(effective.header.portals.len(), 2);
    assert_eq!(effective.header.spawn, effective.source_header.spawn);
    assert_eq!(effective.header.spaces[..2], effective.source_header.spaces);
    assert_eq!(
        effective.header.portals[0],
        effective.source_header.portals[0]
    );
    assert_eq!(
        effective.header.record_bases,
        effective.source_header.record_bases
    );
    let added = &effective.header.portals[1];
    assert_eq!(effective.bindings.portal_key(&added.id), Some(&portal));
    assert_eq!(effective.bindings.portal_priority(&added.id), 5);
    assert_eq!(added.endpoints("courtyard").unwrap().1.space, room);
    assert_eq!(added.endpoints(room).unwrap().1.space, "courtyard");
    assert_eq!(
        effective
            .bindings
            .effective_sun(room, None)
            .unwrap()
            .illuminance,
        800.
    );
    let catalog = crate::records::prepare_catalog(&assets, &effective.header, &open(), None)
        .unwrap()
        .catalog;
    let native = NativeWorld::new_with_graph(
        effective.header.clone(),
        effective.source_header,
        catalog,
        effective.bindings.clone(),
    )
    .unwrap();
    assert_eq!(native.space_id(&space), Some(room));
    assert!(native.prepared_scene_fingerprint(room).is_some());
    let (scene, bytes) = native
        .read_projected_scene(&assets, room, &mut 0)
        .unwrap()
        .unwrap();
    assert!(scene.placements.is_empty());
    assert_eq!(bytes, 0);

    let restored_assets = Vfs::new(vec![Mount::loose(&base).unwrap()]);
    let restored_store = RecordStore::open_for_cooking(&restored_assets, &registry)
        .unwrap()
        .unwrap();
    let restored = project(
        &restored_assets,
        &owners,
        &restored_store,
        &WORLD_KEY.parse().unwrap(),
        &EffectivePlacements::default(),
        4 << 20,
    )
    .unwrap();
    assert!(restored.bindings.room_for(&space).is_none());
    assert_eq!(restored.header.portals, restored.source_header.portals);
    assert!(Arc::ptr_eq(&restored.header, &restored.source_header));

    package.records.last_mut().unwrap().value.as_mut().unwrap()["a"]["pose"]["translation"] =
        json!([11., 1.65, 5.]);
    write(
        AUTHORING_KEY,
        mundus_records::authoring::render(&package).as_bytes(),
    );
    let error = project(
        &assets,
        &owners,
        &open(),
        &WORLD_KEY.parse().unwrap(),
        &EffectivePlacements::default(),
        4 << 20,
    )
    .err()
    .unwrap();
    assert!(
        error
            .to_string()
            .contains("frame extends outside space mundus.base:0xa1"),
        "{error}"
    );
}

fn put(document: &mut PackageDocument, kind: &str, value: Value) -> RecordKey {
    let key = document.allocate_key().unwrap();
    document.records.push(OperationDocument {
        key: key.clone(),
        schema: format!("mundus.native.{kind}").parse().unwrap(),
        version: 1,
        editor_id: None,
        op: Operation::Put,
        value: Some(value),
    });
    key
}
