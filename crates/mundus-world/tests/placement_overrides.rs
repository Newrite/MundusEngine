use std::{collections::BTreeSet, fs, path::Path, sync::Arc};

use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::{
    Bounds, NativeWorld, Placement, PlacementMarker, SpaceScene, WorldIndex,
    placement_overrides::{PlacementOverride, PlacementSource, ResidentPlacementOverrides, key},
};

const WORLD: &str = "portal-lab";
const SPACE: &str = "courtyard";

#[path = "../examples/support/portal_lab.rs"]
mod portal_lab_records;

fn source(mounts: u64) -> PlacementSource {
    PlacementSource { base: 1, mounts }
}

fn fixture() -> (NativeWorld, SpaceScene) {
    let mut world = WorldIndex::from_bytes(include_bytes!(
        "../../../data/portal-lab/world/portal-lab/index.json"
    ))
    .unwrap();
    let space = world.spaces.iter_mut().find(|s| s.id == SPACE).unwrap();
    space.bounds = Bounds {
        min: [-2000.; 3],
        max: [2000.; 3],
    };
    let scene = SpaceScene::from_bytes(include_bytes!(
        "../../../data/portal-lab/world/portal-lab/spaces/courtyard.json"
    ))
    .unwrap();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let assets = Vfs::new(vec![Mount::loose(&path).unwrap()]);
    let catalog = portal_lab_records::portal_lab_catalog(&world, &assets).unwrap();
    let world = NativeWorld::new(Arc::new(world), catalog).unwrap();
    (world, scene)
}

fn write(dir: &Path, id: &str, bytes: &[u8]) {
    let path = dir.join(key(WORLD, SPACE, id).unwrap());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn put(dir: &Path, p: &Placement) {
    let bytes = PlacementOverride::Put {
        placement: p.clone(),
    }
    .into_bytes(WORLD, SPACE, &p.id)
    .unwrap();
    write(dir, &p.id, &bytes);
}

fn remove(dir: &Path, id: &str) {
    write(
        dir,
        id,
        &PlacementOverride::Remove {}
            .into_bytes(WORLD, SPACE, id)
            .unwrap(),
    );
}

fn pack(loose: &Path, packed: &Path) -> Mount {
    let vfs = Vfs::new(vec![Mount::loose(loose).unwrap()]);
    publish(&vfs, packed).unwrap();
    Mount::packed(packed).unwrap()
}

#[test]
fn disjoint_packed_mods_merge_and_same_key_withdraws_to_lower_then_base() {
    let (world, scene) = fixture();
    let mut state = ResidentPlacementOverrides::new(&world, &scene, 1).unwrap();
    let base = state.effective("floor").unwrap().clone();
    let mut lower_row = base.clone();
    lower_row.pose.translation[0] = -520.;
    lower_row.marker = Some(PlacementMarker::Inspectable);
    lower_row.origin = Some("lower artist pass".into());
    let mut added = lower_row.clone();
    added.id = "new-floor".into();
    let temp = tempfile::tempdir().unwrap();
    let lower = temp.path().join("lower");
    put(&lower, &lower_row);
    remove(&lower, "portal-wall-west");
    let lower = pack(&lower, &temp.path().join("packed-lower"));
    let upper = temp.path().join("upper");
    remove(&upper, "floor");
    remove(&upper, "already-absent");
    put(&upper, &added);
    let upper = pack(&upper, &temp.path().join("packed-upper"));
    let vfs = Vfs::new(vec![lower.clone(), upper]);
    let ids = BTreeSet::from([
        "already-absent".into(),
        "floor".into(),
        "new-floor".into(),
        "portal-wall-west".into(),
    ]);
    let plan = state.prepare(&vfs, &ids, source(1), u64::MAX).unwrap();
    assert!(plan.payload_bytes_read() > 0);
    let changes = state.apply(plan, source(1)).unwrap();
    assert_eq!((&*changes.world, &*changes.space), (WORLD, SPACE));
    assert_eq!(changes.changes.len(), 3);
    assert!(state.effective("portal-wall-west").is_none());
    assert!(state.effective("floor").is_none());
    assert_eq!(state.effective("new-floor"), Some(&added));
    assert!(state.winner_fingerprint("already-absent").is_some());
    let warm = state.prepare(&vfs, &ids, source(1), 0).unwrap();
    assert_eq!(warm.payload_bytes_read(), 0);
    assert!(state.apply(warm, source(1)).unwrap().changes.is_empty());

    let vfs = Vfs::new(vec![lower]);
    let ids = BTreeSet::from(["floor".into(), "portal-wall-west".into()]);
    let plan = state.prepare(&vfs, &ids, source(2), u64::MAX).unwrap();
    let changes = state.apply(plan, source(2)).unwrap().changes;
    assert_eq!(changes.len(), 2);
    let restored = changes.iter().find(|c| c.id == "floor").unwrap();
    assert_eq!(restored.old_cell(), None);
    assert_eq!(restored.new_cell(), Some([-3, 0]));
    assert_eq!(restored.after.as_ref(), Some(&lower_row));
    assert!(state.winner_fingerprint("already-absent").is_none());
    assert!(state.effective("new-floor").is_none());

    let plan = state
        .prepare(&Vfs::new(vec![]), &BTreeSet::new(), source(3), 0)
        .unwrap();
    let changes = state.apply(plan, source(3)).unwrap().changes;
    assert_eq!(changes.len(), 2);
    assert!(state.effective("portal-wall-west").is_some());
    assert_eq!(changes[0].old_cell(), Some([-3, 0]));
    assert_eq!(changes[0].new_cell(), Some([0, 0]));
    assert_eq!(changes[0].before.as_ref(), Some(&lower_row));
    assert_eq!(changes[0].after.as_ref(), Some(&base));
}

#[test]
fn invalid_winner_budget_and_stale_plans_leave_the_resident_state_intact() {
    let (world, scene) = fixture();
    let mut state = ResidentPlacementOverrides::new(&world, &scene, 1).unwrap();
    let mut other = ResidentPlacementOverrides::new(&world, &scene, 1).unwrap();
    let base = state.effective("floor").unwrap().clone();
    let mut moved = base.clone();
    moved.pose.translation[0] = 900.;
    let temp = tempfile::tempdir().unwrap();
    put(temp.path(), &moved);
    let ids = BTreeSet::from(["floor".into(), "z-bad".into()]);
    let vfs = Vfs::new(vec![Mount::loose(temp.path()).unwrap()]);
    let valid = PlacementOverride::Remove {}
        .into_bytes(WORLD, SPACE, "z-bad")
        .unwrap();
    let mut malformed: serde_json::Value = serde_json::from_slice(&valid).unwrap();
    for (field, bad) in [
        ("world", serde_json::json!("other")),
        ("space", serde_json::json!("other")),
        ("id", serde_json::json!("floor")),
        ("version", serde_json::json!(0)),
        (
            "change",
            serde_json::json!({"op":"remove","placement":moved}),
        ),
        ("change", serde_json::json!({"op":"put","placement":moved})),
    ] {
        let previous = malformed[field].take();
        malformed[field] = bad;
        write(
            temp.path(),
            "z-bad",
            &serde_json::to_vec(&malformed).unwrap(),
        );
        assert!(state.prepare(&vfs, &ids, source(1), u64::MAX).is_err());
        assert_eq!(state.effective("floor"), Some(&base));
        malformed[field] = previous;
    }
    write(temp.path(), "z-bad", &valid);
    assert!(state.prepare(&vfs, &ids, source(1), 1).is_err());
    let plan = state.prepare(&vfs, &ids, source(1), u64::MAX).unwrap();
    assert!(other.apply(plan, source(1)).is_err());
    let make = || state.prepare(&vfs, &ids, source(1), u64::MAX).unwrap();
    let (a, b, stale) = (make(), make(), make());
    assert!(state.apply(stale, source(2)).is_err());
    state.apply(a, source(1)).unwrap();
    assert!(state.apply(b, source(1)).is_err());
    assert_eq!(state.effective("floor"), Some(&moved));
    assert!(
        state
            .prepare(&vfs, &BTreeSet::new(), source(2), u64::MAX)
            .is_err()
    );
    put(temp.path(), &base);
    assert!(state.prepare(&vfs, &ids, source(1), u64::MAX).is_err());
    assert!(
        state
            .prepare(&vfs, &ids, PlacementSource { base: 2, mounts: 2 }, u64::MAX)
            .is_err()
    );
}
