use std::{fs, path::Path, sync::Arc};

use mundus_records::{Registry, storage::RecordStore};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    CookOptions, PlacementPages, WORLD_INDEX_KEY, WorldIndex,
    records_native::{self, SurfaceTable},
};
use serde_json::{Value, json};

const INDEX: &[u8] = include_bytes!("../../../data/portal-lab/world/portal-lab/index.json");
const BASE: &[u8] = include_bytes!("../../../data/portal-lab/records/package.json");
const MOD: &[u8] = include_bytes!("../../../data/portal-lab-records-mod/records/package.json");

fn native_only(bytes: &[u8]) -> Value {
    let mut document: Value = serde_json::from_slice(bytes).unwrap();
    document["records"]
        .as_array_mut()
        .unwrap()
        .retain(|record| record["key"] != "mundus.base:0x2");
    document
}

fn mount(root: &Path, document: &Value) -> Mount {
    fs::create_dir_all(root.join("records")).unwrap();
    fs::write(
        root.join("records/package.json"),
        serde_json::to_vec(document).unwrap(),
    )
    .unwrap();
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
    let root = tempfile::tempdir().unwrap();
    let mut mounts = vec![mount(&root.path().join("base"), source)];
    if let Some(overlay) = overlay {
        mounts.push(mount(&root.path().join("mod"), overlay));
    }
    let mut registry = Registry::default();
    records_native::register(&mut registry)?;
    let vfs = Vfs::new(mounts);
    let store = RecordStore::open(&vfs, &registry)
        .map_err(|error| error.to_string())?
        .unwrap();
    SurfaceTable::build(world, &store, &registry)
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
    assert_eq!(SurfaceTable::decode(&bytes, &canonical).unwrap(), incoming);
    assert_eq!(incoming.dependent_texture_slots(&canonical).count(), 1);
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
