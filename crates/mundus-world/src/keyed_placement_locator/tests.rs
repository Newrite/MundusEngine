use super::*;
use crate::{
    BaseAlpha, BaseGeometry, BaseObject, NativeWorld, Pose, Primitive, Space, SpaceScene,
    SpawnPoint, WORLD_FORMAT_VERSION, WORLD_INDEX_FORMAT_VERSION, WorldIndex, WorldRepresentation,
    placement_pages::write_pages,
};

const BUDGET: KeyedPlacementLocatorBudget = KeyedPlacementLocatorBudget {
    host_bytes: 64 << 20,
    read_bytes: 64 << 20,
    published_bytes: 64 << 20,
};

fn row(id: &str, x: f32) -> Placement {
    Placement {
        id: id.into(),
        base: "rock".into(),
        pose: Pose {
            translation: [x, 0.0, 0.0],
            ..Pose::IDENTITY
        },
        marker: None,
        origin: None,
    }
}

fn readers(root: &Path, moved: bool) -> BTreeMap<String, Arc<PlacementPages>> {
    let bounds = Bounds {
        min: [-2000.0; 3],
        max: [2000.0; 3],
    };
    let world = Arc::new(NativeWorld::test_with_bases(
        WorldIndex {
            version: WORLD_INDEX_FORMAT_VERSION,
            representation: WorldRepresentation::Cooked,
            id: "lab".into(),
            spawn: SpawnPoint {
                space: "courtyard".into(),
                pose: Pose::IDENTITY,
            },
            spaces: ["courtyard", "observatory"]
                .into_iter()
                .map(|name| Space {
                    id: name.into(),
                    scene: format!("world/{name}.json"),
                    bounds,
                })
                .collect(),
            portals: Vec::new(),
            textures: Vec::new(),
            record_bases: Vec::new(),
            meshes: Vec::new(),
        },
        vec![BaseObject {
            id: "rock".into(),
            geometry: BaseGeometry::Primitive {
                primitive: Primitive::Box { size: [1.0; 3] },
            },
            color: [1.0; 3],
            alpha: BaseAlpha::Opaque {},
            base_color_texture: None,
            normal_texture: None,
            metallic_roughness_texture: None,
            lod_materials: BTreeMap::new(),
            origin: None,
        }],
    ));
    let mut courtyard = vec![
        row("neighbor", 2.0),
        row("wild", 12.0),
        row("untouched", 900.0),
    ];
    let mut observatory = vec![row("secondary", 1.0), row("untouched-remote", 900.0)];
    if moved {
        observatory.push(row("moved", 20.0));
    } else {
        courtyard.push(row("moved", 5.0));
    }
    let loose = root.join("loose");
    for (space, placements) in world.spaces.iter().zip([courtyard, observatory]) {
        let scene = SpaceScene {
            version: WORLD_FORMAT_VERSION,
            space: space.id.clone(),
            placements,
            terrain: None,
            terrain_pages: None,
            sun: None,
            water_surfaces: Vec::new(),
            grass_patches: Vec::new(),
        };
        write_pages(
            scene,
            &world,
            space,
            &world.geometry_lookup(),
            &mut |key, bytes| {
                let path = loose.join(key);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(path, bytes)
            },
        )
        .unwrap();
    }
    let source = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
    let pack = root.join("packed");
    mundus_vfs::publish(&source, &pack).unwrap();
    let packed = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    world
        .spaces
        .iter()
        .map(|space| {
            let reader = PlacementPages::read(&packed, world.clone(), &space.id).unwrap();
            (space.id.clone(), Arc::new(reader))
        })
        .collect()
}

fn key(local: u32) -> PlacementKey {
    format!("test.base:0x{local:x}").parse().unwrap()
}

fn live(room: &str, id: &str, x: f32, provider: &str) -> KeyedPlacementBinding {
    KeyedPlacementBinding::Found {
        room: room.into(),
        id: id.into(),
        home: PlacementPageId::cell_for_pose(row(id, x).pose),
        provider: provider.parse().unwrap(),
    }
}

fn bindings(moved: bool) -> BTreeMap<PlacementKey, KeyedPlacementBinding> {
    BTreeMap::from([
        (
            key(4),
            if moved {
                live("observatory", "moved", 20.0, "test.mod")
            } else {
                live("courtyard", "moved", 5.0, "test.base")
            },
        ),
        (key(0x85), live("courtyard", "neighbor", 2.0, "test.base")),
        (
            key(0x106),
            live("courtyard", "untouched", 900.0, "test.base"),
        ),
        (
            key(0x187),
            live("observatory", "secondary", 1.0, "test.base"),
        ),
        (
            key(8),
            KeyedPlacementBinding::Removed {
                provider: "test.mod".parse().unwrap(),
            },
        ),
    ])
}

#[test]
fn move_updates_both_cells_and_preserves_a_pinned_predecessor() {
    let scratch = tempfile::tempdir().unwrap();
    let cache = scratch.path().join("locator");
    let previous_pages = readers(&scratch.path().join("before"), false);
    let current_pages = readers(&scratch.path().join("after"), true);
    let (previous, cold) =
        KeyedPlacementLocator::prepare(&cache, "lab", &previous_pages, &bindings(false), BUDGET)
            .unwrap();
    assert_eq!(cold.pages_read, 3);
    let (current, delta) =
        KeyedPlacementLocator::prepare(&cache, "lab", &current_pages, &bindings(true), BUDGET)
            .unwrap();
    assert_eq!(delta.pages_read, 2);
    assert_eq!(delta.shifted_rows, 2);
    assert_eq!(delta.changed_entries, 3);
    assert_eq!(delta.changed_buckets, 3);
    assert_eq!(delta.buckets_read, 3);
    assert_ne!(current.authority(), previous.authority());
    for (locator, room, provider, center) in [
        (&previous, "courtyard", "test.base", 5.0),
        (&current, "observatory", "test.mod", 20.0),
    ] {
        let limit = locator.lookup_budget(&key(4));
        let hit = locator.lookup(&key(4), limit.read_bound).unwrap();
        assert!(hit.bucket_bytes > 0 && hit.page_bytes > 0 && hit.read_bytes() <= limit.read_bound);
        assert!(matches!(hit.outcome, KeyedPlacementLookupOutcome::Found {
            world, room: actual_room, provider: actual_provider, placement, bounds, ..
        } if world == "lab" && actual_room == room && actual_provider.as_str() == provider
            && placement.id == "moved" && bounds.min[0] == center - 0.5));
        assert!(matches!(
            locator.lookup(&key(4), hit.bucket_bytes),
            Err(WorldError::ReadGrant { .. })
        ));
    }
    let removed = current
        .lookup(&key(8), current.lookup_budget(&key(8)).read_bound)
        .unwrap();
    assert!(
        matches!(removed.outcome, KeyedPlacementLookupOutcome::Removed { provider } if provider.as_str() == "test.mod")
    );
    assert_eq!(removed.page_bytes, 0);
    assert_eq!(
        current
            .lookup(&key(99), current.lookup_budget(&key(99)).read_bound)
            .unwrap()
            .outcome,
        KeyedPlacementLookupOutcome::Missing
    );
    let (_, warm) =
        KeyedPlacementLocator::prepare(&cache, "lab", &current_pages, &bindings(true), BUDGET)
            .unwrap();
    assert!(warm.reused);
    assert_eq!(
        (warm.pages_read, warm.buckets_read, warm.published_bytes),
        (0, 0, 0)
    );

    let mut rebound = bindings(true);
    rebound.insert(key(0x85), live("courtyard", "neighbor", 2.0, "test.mod"));
    let (_, provider_change) =
        KeyedPlacementLocator::prepare(&cache, "lab", &current_pages, &rebound, BUDGET).unwrap();
    assert_eq!(
        (
            provider_change.pages_read,
            provider_change.buckets_read,
            provider_change.changed_entries,
            provider_change.shifted_rows
        ),
        (0, 1, 1, 0)
    );

    rebound.insert(key(0x208), live("courtyard", "wild", 12.0, "test.mod"));
    let (_, newly_tracked) =
        KeyedPlacementLocator::prepare(&cache, "lab", &current_pages, &rebound, BUDGET).unwrap();
    assert_eq!(
        (
            newly_tracked.pages_read,
            newly_tracked.buckets_read,
            newly_tracked.added_entries,
            newly_tracked.shifted_rows
        ),
        (1, 0, 1, 0)
    );
}

#[test]
fn grants_and_damaged_private_index_use_normal_preparation() {
    let scratch = tempfile::tempdir().unwrap();
    let cache = scratch.path().join("locator");
    let pages = readers(&scratch.path().join("world"), false);
    let entries = bindings(false);
    assert!(matches!(
        KeyedPlacementLocator::prepare(
            &cache,
            "lab",
            &pages,
            &entries,
            KeyedPlacementLocatorBudget {
                host_bytes: 128,
                read_bytes: BUDGET.read_bytes,
                published_bytes: BUDGET.published_bytes,
            }
        ),
        Err(WorldError::ReadGrant { .. })
    ));
    let (_, first) =
        KeyedPlacementLocator::prepare(&cache, "lab", &pages, &entries, BUDGET).unwrap();
    let bad = scratch.path().join("bad");
    fs::create_dir_all(bad.join("keyed-placement-locator")).unwrap();
    fs::write(bad.join(INDEX), b"malformed").unwrap();
    let source = Vfs::new(vec![Mount::loose(&bad).unwrap()]);
    mundus_vfs::publish(&source, &cache).unwrap();
    let (recovered, stats) =
        KeyedPlacementLocator::prepare(&cache, "lab", &pages, &entries, BUDGET).unwrap();
    assert!(stats.repaired);
    assert_eq!(stats.pages_read, first.pages_read);
    assert!(matches!(
        recovered
            .lookup(&key(4), recovered.lookup_budget(&key(4)).read_bound)
            .unwrap()
            .outcome,
        KeyedPlacementLookupOutcome::Found { .. }
    ));
}
