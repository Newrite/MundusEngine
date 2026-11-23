use std::fs;
use std::path::Path;
use std::sync::Arc;

use mundus_vfs::{Mount, publish};
use serde_json::{Value, json};

use crate::placement_pages::write_pages;
use crate::{
    BaseAlpha, BaseObject, MeshAsset, MeshLod, Pose, Primitive, Space, SpawnPoint,
    WORLD_FORMAT_VERSION, WorldRepresentation,
};

use super::*;

const MODEL: &str = "assets/tree.mesh";
const SPACE: &str = "coast";

fn world() -> Arc<WorldIndex> {
    Arc::new(WorldIndex {
        version: WORLD_FORMAT_VERSION,
        representation: WorldRepresentation::Cooked,
        id: "world".into(),
        spawn: SpawnPoint {
            space: SPACE.into(),
            pose: Pose::IDENTITY,
        },
        spaces: vec![Space {
            id: SPACE.into(),
            scene: "scene.json".into(),
            bounds: Bounds {
                min: [-1000.0; 3],
                max: [1000.0; 3],
            },
        }],
        portals: Vec::new(),
        textures: Vec::new(),
        base_objects: vec![
            BaseObject {
                id: "tree".into(),
                geometry: BaseGeometry::Mesh {
                    mesh: "tree".into(),
                },
                color: [1.0; 3],
                alpha: BaseAlpha::default(),
                base_color_texture: None,
                origin: None,
            },
            BaseObject {
                id: "rock".into(),
                geometry: BaseGeometry::Primitive {
                    primitive: Primitive::Box { size: [1.0; 3] },
                },
                color: [1.0; 3],
                alpha: BaseAlpha::default(),
                base_color_texture: None,
                origin: None,
            },
        ],
        meshes: vec![MeshAsset {
            id: "tree".into(),
            key: MODEL.into(),
            bounds: Bounds {
                min: [-1.0; 3],
                max: [2.0; 3],
            },
            lods: vec![MeshLod {
                vertices: 3,
                indices: 3,
                error: 0.0,
            }],
            skin: None,
        }],
    })
}

fn model(z: f32) -> Vec<u8> {
    let mut bytes = Vec::new();
    for position in [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, z]] {
        for value in position.into_iter().chain([0.0, 0.0, 1.0, 0.0, 0.0]) {
            bytes.extend(value.to_le_bytes());
        }
    }
    for index in [0u32, 1, 2] {
        bytes.extend(index.to_le_bytes());
    }
    bytes
}

fn placement(id: &str, base: &str, x: f32) -> Placement {
    Placement {
        id: id.into(),
        base: base.into(),
        pose: Pose {
            translation: [x, 0.0, 32.0],
            ..Pose::IDENTITY
        },
        marker: None,
        origin: None,
    }
}

fn scene(placements: Vec<Placement>) -> SpaceScene {
    SpaceScene {
        version: WORLD_FORMAT_VERSION,
        space: SPACE.into(),
        placements,
        terrain: None,
        terrain_pages: None,
        sun: None,
        water_surfaces: Vec::new(),
        grass_patches: Vec::new(),
    }
}

fn records(world: &WorldIndex, scene: SpaceScene) -> BTreeMap<String, Vec<u8>> {
    let mut records = BTreeMap::new();
    write_pages(
        scene,
        world,
        &world.spaces[0],
        &world.geometry_lookup(),
        &mut |key, bytes| {
            records.insert(key.to_owned(), bytes.to_vec());
            Ok(())
        },
    )
    .unwrap();
    records
}

fn pack<'a>(
    root: &Path,
    name: &str,
    keys: impl IntoIterator<Item = (&'a String, &'a Vec<u8>)>,
) -> Mount {
    let loose = root.join(format!("{name}-loose"));
    fs::create_dir(&loose).unwrap();
    for (key, bytes) in keys {
        let path = loose.join(key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let packed = root.join(name);
    publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &packed).unwrap();
    Mount::packed(&packed).unwrap()
}

fn plan(
    world: &Arc<WorldIndex>,
    mounts: Vec<Mount>,
    previous: Option<&HlodPlacementIndex>,
    generation: u64,
    budget: &mut HlodReadBudget,
) -> Result<HlodPlan, WorldError> {
    let vfs = Vfs::new(mounts);
    let pages = PlacementPages::read(&vfs, world.clone(), SPACE)?;
    HlodPlan::for_pages(
        &pages,
        HlodScope::all(true),
        generation,
        previous,
        budget,
        |base, budget| {
            if base == "tree" {
                Ok(budget.fingerprint(&vfs, MODEL)?.digest)
            } else {
                Ok([0; 32])
            }
        },
    )
}

fn changed(plan: &HlodPlan) -> Vec<HlodGroupCell> {
    plan.changes().iter().map(|change| change.id.cell).collect()
}

#[test]
fn effective_packs_reconcile_moves_deletions_and_model_winners() {
    use HlodGroupCell::{Cell, Parent};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let world = world();
    let trees = |more: Vec<Placement>| {
        let mut all = vec![
            placement("fixed-tree", "tree", 16.0),
            placement("fixed-rock", "rock", 550.0),
        ];
        all.extend(more);
        records(&world, scene(all))
    };
    let mut original = trees(Vec::new());
    let old_model = model(0.0);
    let new_model = model(0.5);
    assert_eq!(old_model.len(), new_model.len());
    assert_ne!(
        world.meshes[0].decode_lod(0, &old_model).unwrap(),
        world.meshes[0].decode_lod(0, &new_model).unwrap()
    );
    original.insert(MODEL.into(), old_model);
    let base = pack(root, "base", &original);
    let mut cold_budget = HlodReadBudget::new(1 << 20);
    let cold = plan(&world, vec![base.clone()], None, 1, &mut cold_budget).unwrap();
    assert_eq!(cold.decoded_pages(), 2);
    assert!(cold_budget.used_bytes() > 0);
    let cold = cold.accept(1, None).unwrap();
    let mut zero = HlodReadBudget::new(0);
    let warm = plan(&world, vec![base.clone()], Some(&cold), 2, &mut zero).unwrap();
    assert!(warm.changes().is_empty());
    assert_eq!(warm.decoded_pages(), 0);
    assert_eq!(zero.used_bytes(), 0);

    let added_records = trees(vec![placement("mod-tree", "tree", 40.0)]);
    let addition = pack(
        root,
        "add",
        added_records
            .iter()
            .filter(|(key, value)| original.get(*key) != Some(*value)),
    );
    let mut budget = HlodReadBudget::new(1 << 20);
    let added = plan(
        &world,
        vec![base.clone(), addition.clone()],
        Some(&cold),
        2,
        &mut budget,
    )
    .unwrap();
    assert_eq!(added.decoded_pages(), 1);
    assert_eq!(changed(&added), [Cell([0, 0]), Parent([0, 0])]);
    let added = added.accept(2, Some(&cold)).unwrap();

    let moved_records = trees(vec![placement("mod-tree", "tree", 280.0)]);
    let movement = pack(
        root,
        "move",
        moved_records
            .iter()
            .filter(|(key, value)| added_records.get(*key) != Some(*value)),
    );
    let moved = plan(
        &world,
        vec![base.clone(), addition.clone(), movement.clone()],
        Some(&added),
        3,
        &mut budget,
    )
    .unwrap();
    assert_eq!(moved.decoded_pages(), 2);
    assert_eq!(
        changed(&moved),
        [Cell([0, 0]), Cell([1, 0]), Parent([0, 0])]
    );
    let moved = moved.accept(3, Some(&added)).unwrap();

    let removed_records = trees(Vec::new());
    let deletion = pack(
        root,
        "delete",
        removed_records
            .iter()
            .filter(|(key, value)| moved_records.get(*key) != Some(*value)),
    );
    let removed = plan(
        &world,
        vec![base.clone(), addition, movement, deletion],
        Some(&moved),
        4,
        &mut zero,
    )
    .unwrap();
    assert_eq!(removed.decoded_pages(), 0);
    assert_eq!(changed(&removed), [Cell([1, 0]), Parent([0, 0])]);
    assert_eq!(removed.changes()[0].fingerprint, None);
    let removed = removed.accept(4, Some(&moved)).unwrap();

    let overlay_model = pack(root, "model", &BTreeMap::from([(MODEL.into(), new_model)]));
    let winner = plan(
        &world,
        vec![base.clone(), overlay_model.clone()],
        Some(&removed),
        5,
        &mut zero,
    )
    .unwrap();
    assert_eq!(winner.decoded_pages(), 0);
    assert_eq!(changed(&winner), [Cell([0, 0]), Parent([0, 0])]);
    assert!(winner.changes().iter().all(|change| {
        !change.placements_changed && change.changed_bases == BTreeSet::from(["tree".into()])
    }));
    assert!(winner.accept(6, Some(&removed)).is_none());

    let irrelevant = pack(
        root,
        "unrelated",
        &BTreeMap::from([("extra.txt".into(), vec![2])]),
    );
    for mounts in [
        vec![irrelevant.clone(), overlay_model.clone(), base.clone()],
        vec![overlay_model, base, irrelevant],
    ] {
        let unchanged = plan(&world, mounts, Some(&removed), 5, &mut zero).unwrap();
        assert!(unchanged.changes().is_empty());
        assert_eq!(unchanged.decoded_pages(), 0);
    }
}

#[test]
fn warm_reuse_requires_current_body_and_bounds_authority() {
    let directory = tempfile::tempdir().unwrap();
    let world = world();
    let mut rows = records(&world, scene(vec![placement("tree", "tree", 20.0)]));
    rows.insert(MODEL.into(), model(0.0));
    let base = pack(directory.path(), "base", &rows);
    let mut budget = HlodReadBudget::new(1 << 20);
    let index = plan(&world, vec![base.clone()], None, 1, &mut budget)
        .unwrap()
        .accept(1, None)
        .unwrap();
    let page_key = PlacementPages::read(&Vfs::new(vec![base.clone()]), world.clone(), SPACE)
        .unwrap()
        .page_key(PlacementPageId {
            cell: [0, 0],
            shard: 0,
        });
    let mut body = rows[&page_key].clone();
    body[0] = b' ';
    let overlay = pack(
        directory.path(),
        "wrong-body",
        &BTreeMap::from([(page_key, body)]),
    );
    assert!(
        plan(
            &world,
            vec![base.clone(), overlay],
            Some(&index),
            2,
            &mut budget
        )
        .is_err()
    );
    let mut changed_world = (*world).clone();
    changed_world.meshes[0].bounds.max[0] += 1.0;
    assert!(
        plan(
            &Arc::new(changed_world),
            vec![base],
            Some(&index),
            2,
            &mut budget,
        )
        .is_err()
    );
}

#[test]
fn reshuffling_storage_shards_preserves_authoritative_group_identity() {
    let directory = tempfile::tempdir().unwrap();
    let world = world();
    let placements: Vec<_> = (0..1025)
        .map(|index| placement(&format!("tree-{index:04}"), "tree", 20.0))
        .collect();
    let mut rows = records(&world, scene(placements.clone()));
    rows.insert(MODEL.into(), model(0.0));
    let base = pack(directory.path(), "base", &rows);
    let mut budget = HlodReadBudget::new(1 << 20);
    let baseline = plan(&world, vec![base.clone()], None, 1, &mut budget)
        .unwrap()
        .accept(1, None)
        .unwrap();

    let vfs = Vfs::new(vec![base.clone()]);
    let pages = PlacementPages::read(&vfs, world.clone(), SPACE).unwrap();
    let index_key = PlacementPages::index_key(&world.id, SPACE);
    let mut metadata: Value = serde_json::from_slice(&rows[&index_key]).unwrap();
    let mut alternate = BTreeMap::new();
    for (shard, changed) in [&placements[1..], &placements[..1]].into_iter().enumerate() {
        let id = pages.pages()[shard].id;
        let body = serde_json::to_vec(&json!({
            "version": 1,
            "id": id,
            "placements": changed,
        }))
        .unwrap();
        metadata["pages"][shard]["payload"] = json!({
            "byte_len": body.len(),
            "digest": blake3::hash(&body).to_hex().as_str(),
        });
        alternate.insert(pages.page_key(id), body);
    }
    alternate.insert(index_key, serde_json::to_vec(&metadata).unwrap());
    let restriped = pack(directory.path(), "shards", &alternate);
    let same = plan(
        &world,
        vec![base, restriped],
        Some(&baseline),
        2,
        &mut budget,
    )
    .unwrap();
    assert_eq!(same.decoded_pages(), 2);
    assert!(same.changes().is_empty());
}

#[test]
fn resident_edits_keep_the_old_and_new_signed_owners() {
    use HlodGroupCell::{Cell, Parent};

    let world = world();
    let original = placement("inspectable", "tree", -10.0);
    let moved = placement("inspectable", "tree", 10.0);
    let initial = scene(vec![original.clone()]);
    let current = scene(vec![moved.clone()]);
    let scope = HlodScope::rectangle([-1, 0], [0, 0], true).unwrap();
    let mut budget = HlodReadBudget::new(0);
    let read_base = |_: &str, _: &mut HlodReadBudget| Ok([0; 32]);
    let baseline = HlodPlan::for_resident(
        &world,
        HlodResidentPlacements::Snapshot(&initial),
        scope,
        1,
        None,
        &mut budget,
        read_base,
    )
    .unwrap()
    .accept(1, None)
    .unwrap();
    let plan = HlodPlan::for_resident(
        &world,
        HlodResidentPlacements::Edited {
            current: &current,
            predecessor: 1,
            edits: &[HlodPlacementEdit {
                before: Some(&original),
                after: Some(&moved),
            }],
        },
        scope,
        2,
        Some(&baseline),
        &mut budget,
        read_base,
    )
    .unwrap();
    assert_eq!(
        changed(&plan),
        [Cell([-1, 0]), Cell([0, 0]), Parent([-1, 0]), Parent([0, 0])]
    );
    assert_eq!(plan.changes()[0].fingerprint, None);
    assert_eq!(plan.changes()[2].fingerprint, None);
    assert_eq!(plan.predecessor(), Some(1));
    assert!(plan.accept(2, Some(&baseline)).is_some());
}
