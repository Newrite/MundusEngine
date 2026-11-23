use super::*;
use crate::placement_overrides::{PlacementOverride, key};
use crate::{
    BaseAlpha, BaseGeometry, BaseObject, Pose, Primitive, SpawnPoint, WORLD_FORMAT_VERSION,
};

fn row(id: &str, x: f32) -> Placement {
    Placement {
        id: id.into(),
        base: "rock".into(),
        pose: Pose {
            translation: [x, 0., 1.],
            ..Pose::IDENTITY
        },
        marker: None,
        origin: None,
    }
}

fn records() -> (Arc<WorldIndex>, SpaceScene) {
    let world = WorldIndex {
        id: "world".into(),
        version: WORLD_FORMAT_VERSION,
        representation: WorldRepresentation::Cooked,
        spaces: vec![Space {
            id: "coast".into(),
            scene: "world/coast.json".into(),
            bounds: Bounds {
                min: [-2000.; 3],
                max: [2000.; 3],
            },
        }],
        spawn: SpawnPoint {
            space: "coast".into(),
            pose: Pose::IDENTITY,
        },
        portals: vec![],
        meshes: vec![],
        textures: vec![],
        base_objects: vec![BaseObject {
            id: "rock".into(),
            geometry: BaseGeometry::Primitive {
                primitive: Primitive::Box { size: [1.; 3] },
            },
            color: [1.; 3],
            alpha: BaseAlpha::default(),
            base_color_texture: None,
            origin: None,
        }],
    };
    let mut placements: Vec<_> = (0..=PAGE_ROWS)
        .map(|i| row(&format!("id-{i:04}"), 1.))
        .collect();
    placements.push(row("untouched", 770.));
    let scene = SpaceScene {
        version: WORLD_FORMAT_VERSION,
        space: "coast".into(),
        placements,
        terrain: None,
        terrain_pages: None,
        sun: None,
        water_surfaces: vec![],
        grass_patches: vec![],
    };
    (Arc::new(world), scene)
}

fn seed(root: &Path, world: &WorldIndex, scene: &SpaceScene) -> (Vfs, PathBuf) {
    let loose = root.join("loose");
    let mut write = |key: &str, bytes: &[u8]| {
        let path = loose.join(key);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, bytes)
    };
    write(crate::WORLD_INDEX_KEY, &encode(world).unwrap()).unwrap();
    write(&world.spaces[0].scene, &encode(scene).unwrap()).unwrap();
    write_pages(
        scene.clone(),
        world,
        &world.spaces[0],
        &world.geometry_lookup(),
        &mut write,
    )
    .unwrap();
    let staged = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
    let base = root.join("assets");
    let pack = root.join("pages");
    mundus_vfs::publish(&staged, &base).unwrap();
    mundus_vfs::publish(&staged, &pack).unwrap();
    (packed(&base).unwrap(), pack)
}

fn mods(root: &Path, edits: Vec<(&str, PlacementOverride)>) -> (Vfs, BTreeSet<String>) {
    let mut ids = BTreeSet::new();
    for (id, op) in edits {
        let path = root.join(key("world", "coast", id).unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, op.into_bytes("world", "coast", id).unwrap()).unwrap();
        ids.insert(id.into());
    }
    (Vfs::new(vec![Mount::loose(root).unwrap()]), ids)
}

fn source(mounts: u64) -> PlacementSource {
    PlacementSource { base: 1, mounts }
}

fn budget(read_body_bytes: u64) -> PlacementPublishBudget {
    PlacementPublishBudget {
        read_body_bytes,
        staged_bytes: 1 << 20,
        published_bytes: 1 << 21,
    }
}

#[test]
fn local_pages_move_restripe_restore_and_keep_source_owners_separate() {
    let temp = tempfile::tempdir().unwrap();
    let (world, scene) = records();
    let (assets, directory) = seed(temp.path(), &world, &scene);
    let resolver = ResidentPlacementOverrides::new(&world, &scene, 1).unwrap();
    let mut owner =
        PlacementPagePublisher::open(&assets, &directory, world.clone(), resolver, u64::MAX)
            .unwrap();
    let old = owner.pages().clone();
    let id = PlacementPageId {
        cell: [0, 0],
        shard: 0,
    };
    let retired = PlacementPageId {
        cell: [0, 0],
        shard: 1,
    };
    let read = old.descriptor(id).unwrap().byte_len() + old.descriptor(retired).unwrap().byte_len();
    let (overrides, ids) = mods(
        &temp.path().join("mod"),
        vec![(
            "id-0000",
            PlacementOverride::Put {
                placement: row("id-0000", -520.),
            },
        )],
    );
    let plan = owner
        .overrides()
        .prepare(&overrides, &ids, source(1), u64::MAX)
        .unwrap();
    assert!(owner.publish(plan, || source(1), budget(read - 1)).is_err());
    assert_eq!(
        owner.overrides().effective("id-0000"),
        Some(&row("id-0000", 1.))
    );
    let plan = owner
        .overrides()
        .prepare(&overrides, &ids, source(1), u64::MAX)
        .unwrap();
    let (delta, stats) = owner.publish(plan, || source(1), budget(read)).unwrap();
    assert_eq!(delta.changes[0].old_cell(), Some([0, 0]));
    assert_eq!(delta.changes[0].new_cell(), Some([-3, 0]));
    assert_eq!(stats.removed_entries, 1);
    let new = owner.pages().clone();
    assert!(new.read_page(retired).is_err());
    assert_eq!(old.read_page(retired).unwrap().len(), 1);
    assert!(
        packed(&directory)
            .unwrap()
            .resource_fingerprint(&old.page_key(retired), 0)
            .is_err()
    );
    let stale = new
        .source()
        .0
        .resource_fingerprint(&new.page_key(id), 0)
        .unwrap()
        .fingerprint;
    assert_ne!(new.page_fingerprint(id, 0).unwrap().fingerprint, stale);
    assert_eq!(old.page_fingerprint(id, 0).unwrap().fingerprint, stale);
    assert_eq!(new.read_page(id).unwrap()[0].id, "id-0001");
    // Restart reconstructs current mod winners from the canonical scene before verifying pages.
    let mut reopened = ResidentPlacementOverrides::new(&world, &scene, 1).unwrap();
    let plan = reopened
        .prepare(&overrides, &ids, source(1), u64::MAX)
        .unwrap();
    reopened.apply(plan, source(1)).unwrap();
    let mut reopened =
        PlacementPagePublisher::open(&assets, &directory, world.clone(), reopened, u64::MAX)
            .unwrap();
    let plan = reopened
        .overrides()
        .prepare(&Vfs::new(vec![]), &BTreeSet::new(), source(2), 0)
        .unwrap();
    reopened
        .publish(plan, || source(2), budget(u64::MAX))
        .unwrap();
    assert_eq!(reopened.pages().index_fingerprint, old.index_fingerprint);
    assert_eq!(
        reopened
            .pages()
            .page_fingerprint(retired, 0)
            .unwrap()
            .fingerprint,
        old.page_fingerprint(retired, 0).unwrap().fingerprint
    );
}

#[test]
fn local_pages_zero_row_cut_stales_competing_writer_without_advancing_its_resolver() {
    let temp = tempfile::tempdir().unwrap();
    let (world, scene) = records();
    let (assets, directory) = seed(temp.path(), &world, &scene);
    let open = || {
        PlacementPagePublisher::open(
            &assets,
            &directory,
            world.clone(),
            ResidentPlacementOverrides::new(&world, &scene, 1).unwrap(),
            u64::MAX,
        )
        .unwrap()
    };
    let (mut a, mut b) = (open(), open());
    let old = a.pages().clone();
    let (vfs, ids) = mods(
        &temp.path().join("mod"),
        vec![("absent", PlacementOverride::Remove {})],
    );
    let prep = |owner: &PlacementPagePublisher<'_>| {
        owner
            .overrides()
            .prepare(&vfs, &ids, source(1), u64::MAX)
            .unwrap()
    };
    let (pa, pb) = (prep(&a), prep(&b));
    assert!(
        a.publish(pa, || source(1), budget(0))
            .unwrap()
            .0
            .changes
            .is_empty()
    );
    assert_eq!(a.pages().index_fingerprint, old.index_fingerprint);
    assert!(
        matches!(b.publish(pb,||source(1),budget(0)),Err(WorldError::Io{source,..}) if source.kind()==io::ErrorKind::WouldBlock)
    );
    assert!(b.overrides().winner_fingerprint("absent").is_none());
    assert!(a.overrides().winner_fingerprint("absent").is_some());
    assert_eq!(
        b.pages().read_page(old.pages()[0].id).unwrap(),
        old.read_page(old.pages()[0].id).unwrap()
    );
}

#[test]
fn local_pages_last_removal_checks_source_again_at_the_publication_cut() {
    use std::cell::Cell;

    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.placements = vec![row("solo", -2.)];
    let (assets, directory) = seed(temp.path(), &world, &scene);
    let mut foreign = scene.clone();
    foreign.placements[0].origin = Some("other source".into());
    let wrong = ResidentPlacementOverrides::new(&world, &foreign, 1).unwrap();
    assert!(
        PlacementPagePublisher::open(&assets, &directory, world.clone(), wrong, u64::MAX).is_err()
    );
    let resolver = ResidentPlacementOverrides::new(&world, &scene, 1).unwrap();
    let mut owner =
        PlacementPagePublisher::open(&assets, &directory, world.clone(), resolver, u64::MAX)
            .unwrap();
    let old = owner.pages().clone();
    let (vfs, ids) = mods(
        &temp.path().join("mod"),
        vec![("solo", PlacementOverride::Remove {})],
    );
    let prepare = |p: &PlacementPagePublisher<'_>| {
        p.overrides()
            .prepare(&vfs, &ids, source(1), u64::MAX)
            .unwrap()
    };
    let first = prepare(&owner);
    let checked = Cell::new(false);
    assert!(
        owner
            .publish(
                first,
                || if checked.replace(true) {
                    source(2)
                } else {
                    source(1)
                },
                budget(u64::MAX)
            )
            .is_err()
    );
    assert!(owner.overrides().effective("solo").is_some());
    assert!(
        packed(&directory)
            .unwrap()
            .resource_fingerprint(&owner_key(&old), 0)
            .is_err()
    );
    let retry = prepare(&owner);
    owner
        .publish(retry, || source(1), budget(u64::MAX))
        .unwrap();
    assert_eq!(owner.pages().placement_count(), 0);
    assert!(owner.pages().pages().is_empty());
    assert_eq!(old.read_page(old.pages()[0].id).unwrap(), scene.placements);
}
