use std::{fs, path::PathBuf};

use super::*;

const RECIPE: &str = "settings/forest-far-lods.json";
const PROFILE: &str = "forest-far";
const RECORD_GRANT: u64 = 256 << 10;

fn texture_mod(source: &Vfs, asset: &ForestGeometryAsset, directory: &Path) -> Mount {
    let key = &asset.texture.as_ref().unwrap().asset.key;
    let mut bytes = source.read(key).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    let loose = directory.join("loose");
    write_staged(&loose, key, &bytes).unwrap();
    let package = directory.join("mod");
    mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &package).unwrap();
    Mount::packed(&package).unwrap()
}

#[test]
#[ignore = "requires the ordinary packed Coastal forest world"]
fn repairs_only_effective_mod_donors_and_reopens_without_writes() {
    let base = PathBuf::from(
        std::env::var_os("MUNDUS_COASTAL_FOREST_PACK")
            .expect("one ordinary cooked Coastal forest pack"),
    );
    let mount = Mount::packed(&base).unwrap();
    let source = Vfs::new(vec![mount.clone()]);
    let world = Arc::new(WorldIndex::from_bytes(&source.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let world = crate::records::cooked_world_view(&source, &world).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let output =
        crate::hlod::dedicated_output(&temp.path().join("derived"), [&base as &Path]).unwrap();
    let original = reconcile(
        std::slice::from_ref(&mount),
        RECIPE,
        &output,
        RECORD_GRANT,
        || true,
    )
    .unwrap();
    assert!(!output.exists());
    assert_eq!(original.reused_assets, 12);
    let stock = ForestGeometry::open(original.vfs, world.clone(), PROFILE, RECIPE, RECORD_GRANT)
        .unwrap()
        .unwrap();
    let before = |base: &str| {
        stock
            .assets()
            .iter()
            .find(|asset| asset.base == base)
            .unwrap()
    };
    let oak = before("valley-oak-trunk");
    let alder = before("woody-alder-trunk");
    let oak_mod = texture_mod(&source, oak, &temp.path().join("oak"));
    let alder_mod = texture_mod(&source, alder, &temp.path().join("alder"));
    let modified = [mount.clone(), oak_mod.clone()];
    let repaired = reconcile(&modified, RECIPE, &output, RECORD_GRANT, || true).unwrap();
    assert_eq!(repaired.rebuilt_assets, [oak.base.clone()]);
    assert_eq!(repaired.reused_assets, 11);
    assert!(repaired.source_payload_bytes > 0);
    assert_eq!(repaired.publication.unwrap().entries.written_entries, 2);
    let cache_keys = || {
        Vfs::new(vec![Mount::packed(&output).unwrap()])
            .keys()
            .unwrap()
    };
    assert_eq!(cache_keys().len(), 2);
    assert!(cache_keys().contains(&oak.mesh.key));
    let first = ForestGeometry::open(repaired.vfs, world.clone(), PROFILE, RECIPE, RECORD_GRANT)
        .unwrap()
        .unwrap();
    let first_oak = first
        .assets()
        .iter()
        .find(|asset| asset.base == oak.base)
        .unwrap();
    assert_ne!(first_oak.source_material, oak.source_material);
    for asset in first.assets().iter().filter(|asset| asset.base != oak.base) {
        let original = before(&asset.base);
        assert_eq!(asset.source_material, original.source_material);
        assert_eq!(asset.mesh_body.resource(), original.mesh_body.resource());
    }

    let marker = output.join("active.idx");
    let previous = fs::read(&marker).unwrap();
    let warm = reconcile(&modified, RECIPE, &output, RECORD_GRANT, || true).unwrap();
    assert_eq!(warm.manifest, first.fingerprint());
    assert_eq!(warm.source_payload_bytes, 0);
    assert!(warm.rebuilt_assets.is_empty() && warm.publication.is_none());
    assert_eq!(fs::read(&marker).unwrap(), previous);
    assert!(matches!(
        reconcile(&modified, RECIPE, &output, 1, || true),
        Err(WorldError::ReadGrant { .. })
    ));
    assert!(
        matches!(reconcile(&modified, RECIPE, &output, RECORD_GRANT, || false), Err(WorldError::Io { source, .. }) if source.kind() == io::ErrorKind::Interrupted)
    );
    assert_eq!(fs::read(&marker).unwrap(), previous);

    let second = reconcile(
        &[mount.clone(), oak_mod, alder_mod.clone()],
        RECIPE,
        &output,
        RECORD_GRANT,
        || true,
    )
    .unwrap();
    assert_eq!(second.rebuilt_assets, [alder.base.clone()]);
    assert_eq!(second.publication.unwrap().entries.written_entries, 2);
    assert_eq!(cache_keys().len(), 3);
    let second = ForestGeometry::open(second.vfs, world.clone(), PROFILE, RECIPE, RECORD_GRANT)
        .unwrap()
        .unwrap();
    let second_oak = second
        .assets()
        .iter()
        .find(|asset| asset.base == oak.base)
        .unwrap();
    assert_eq!(second_oak.source_material, first_oak.source_material);
    assert_eq!(
        second_oak.mesh_body.resource(),
        first_oak.mesh_body.resource()
    );

    let restored = reconcile(
        &[mount.clone(), alder_mod.clone()],
        RECIPE,
        &output,
        RECORD_GRANT,
        || true,
    )
    .unwrap();
    assert!(restored.rebuilt_assets.is_empty());
    assert_eq!(restored.source_payload_bytes, 0);
    let stats = restored.publication.unwrap();
    assert_eq!(stats.removed_entries, 1);
    assert_eq!(stats.entries.written_entries, 1);
    assert!(!cache_keys().contains(&oak.mesh.key));
    let restored = ForestGeometry::open(restored.vfs, world.clone(), PROFILE, RECIPE, RECORD_GRANT)
        .unwrap()
        .unwrap();
    let restored_oak = restored
        .assets()
        .iter()
        .find(|asset| asset.base == oak.base)
        .unwrap();
    assert_eq!(restored_oak.source_material, oak.source_material);
    assert_eq!(restored_oak.mesh_body.resource(), oak.mesh_body.resource());

    // An effective recipe change affects its selected donor, even when the
    // manifest's global recipe fingerprint changes for every published row.
    let mut recipe: serde_json::Value =
        serde_json::from_slice(&source.read(RECIPE).unwrap()).unwrap();
    let selection = recipe["assets"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|selection| selection["base"].as_str() == Some(&oak.base))
        .unwrap();
    let components = oak.levels[1].components - 1;
    selection["components"][1] = serde_json::json!(components);
    let loose = temp.path().join("recipe-loose");
    write_staged(&loose, RECIPE, &serde_json::to_vec(&recipe).unwrap()).unwrap();
    let pack = temp.path().join("recipe-pack");
    mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &pack).unwrap();
    let changed_recipe = reconcile(
        &[mount, alder_mod, Mount::packed(&pack).unwrap()],
        RECIPE,
        &output,
        RECORD_GRANT,
        || true,
    )
    .unwrap();
    assert_eq!(changed_recipe.rebuilt_assets, [oak.base.clone()]);
    assert_eq!(changed_recipe.reused_assets, 11);
    let current = ForestGeometry::open(changed_recipe.vfs, world, PROFILE, RECIPE, RECORD_GRANT)
        .unwrap()
        .unwrap();
    let current_oak = current
        .assets()
        .iter()
        .find(|asset| asset.base == oak.base)
        .unwrap();
    assert_eq!(current_oak.levels[1].components, components);
    assert_ne!(current_oak.mesh_body.resource(), oak.mesh_body.resource());
}
