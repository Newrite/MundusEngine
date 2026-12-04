use super::*;
use crate::{PlacementLookup, PlacementLookupOutcome};

fn effective_rows(pages: &PlacementPages) -> BTreeMap<String, Placement> {
    let mut rows = BTreeMap::new();
    for desc in pages.pages() {
        for row in pages.read_page(desc.id).unwrap() {
            assert!(rows.insert(row.id.clone(), row).is_none());
        }
    }
    rows
}

fn assert_lookup_row(
    lookup: &Arc<PlacementLookup>,
    oracle: &BTreeMap<String, Placement>,
    expected: &Placement,
    resources: usize,
) {
    let request = lookup.prepare(&expected.id).unwrap();
    let grant = request.read_bound();
    let result = request.read(grant).unwrap();
    let PlacementLookupOutcome::Found(actual) = result.outcome else {
        panic!("lookup lost placement {}", expected.id);
    };
    assert_eq!(&actual, expected);
    assert_eq!(oracle.get(&actual.id), Some(&actual));
    assert!(result.read_bytes > 0 && result.read_bytes <= grant);
    assert_eq!(result.resources_read, resources);
}

#[test]
fn cold_lookup_resolves_winners_across_restriping_and_withdrawal() {
    let temp = tempfile::tempdir().unwrap();
    let (world, scene) = records();
    let assets = ordinary(&temp.path().join("source"), &world, &scene);
    let source = load_test_world(&assets, 1 << 20).unwrap().with_lookup();
    let cache = temp.path().join("cache");
    let resolve = |mounts: &Vfs| {
        source
            .resolve("coast", mounts, &cache, limits(1 << 21), || true)
            .unwrap()
    };
    let base = resolve(&assets);
    let base_oracle = effective_rows(&base.pages);
    let base_lookup = base.open_lookup(1 << 20).unwrap().unwrap();
    let delayed_base = base_lookup.prepare("id-0000").unwrap();

    let mut moved_row = row("id-0000", -520.);
    moved_row.origin = Some("moved by a mod".into());
    moved_row.marker = Some(crate::PlacementMarker::Inspectable);
    let added_row = row("added", 1150.);
    let put = |placement: Placement| PlacementOverride::Put { placement };
    let move_mount = mod_mount(
        &temp.path().join("move"),
        &moved_row.id,
        put(moved_row.clone()),
    );
    let add_mount = mod_mount(
        &temp.path().join("add"),
        &added_row.id,
        put(added_row.clone()),
    );
    let active_mods = Vfs::new(vec![move_mount.clone(), add_mount.clone()]);
    let moved = resolve(&active_mods);
    let retired_shard = PlacementPageId {
        cell: [0, 0],
        shard: 1,
    };
    assert_eq!(
        base.pages.read_page(retired_shard).unwrap(),
        vec![row("id-1024", 1.)]
    );
    assert!(moved.pages.read_page(retired_shard).is_err());
    // Delta reconciliation already opened the canonical index to locate the moved ID.
    let moved_lookup = moved.open_lookup(0).unwrap().unwrap();
    assert_eq!(moved_lookup.metadata_read_bytes(), 0);
    // A separate warm reopen of this modded snapshot needs the divergent base index.
    let reopened = resolve(&active_mods);
    assert!(matches!(
        reopened.open_lookup(0),
        Err(WorldError::ReadGrant { .. })
    ));
    assert!(
        reopened
            .open_lookup(1 << 20)
            .unwrap()
            .unwrap()
            .metadata_read_bytes()
            > 0
    );
    let moved_oracle = effective_rows(&moved.pages);
    let mut expected = base_oracle.clone();
    expected.insert(moved_row.id.clone(), moved_row.clone());
    expected.insert(added_row.id.clone(), added_row.clone());
    assert_eq!(moved_oracle, expected);
    assert_lookup_row(&moved_lookup, &moved_oracle, &moved_row, 1);
    assert_lookup_row(&moved_lookup, &moved_oracle, &added_row, 1);
    assert_lookup_row(&moved_lookup, &moved_oracle, &row("id-1024", 1.), 2);

    let remove = mod_mount(
        &temp.path().join("remove"),
        "id-0000",
        PlacementOverride::Remove {},
    );
    // Keep the lower move winner mounted so that removal also exercises mount precedence.
    let removed = resolve(&Vfs::new(vec![move_mount, add_mount, remove]));
    let removed_oracle = effective_rows(&removed.pages);
    expected.remove("id-0000");
    assert_eq!(removed_oracle, expected);
    let removed_lookup = removed.open_lookup(1 << 20).unwrap().unwrap();
    let request = removed_lookup.prepare("id-0000").unwrap();
    let grant = request.read_bound();
    let removal = request.read(grant).unwrap();
    assert!(matches!(removal.outcome, PlacementLookupOutcome::Removed));
    assert!(removal.resources_read <= 1 && removal.read_bytes <= grant);

    let restored = resolve(&assets);
    let restored_lookup = restored.open_lookup(1 << 20).unwrap().unwrap();
    assert_eq!(restored.authority, base.authority);
    assert_eq!(effective_rows(&restored.pages), base_oracle);
    assert_lookup_row(&restored_lookup, &base_oracle, &row("id-0000", 1.), 2);
    let request = restored_lookup.prepare("added").unwrap();
    let grant = request.read_bound();
    let missing = request.read(grant).unwrap();
    assert!(matches!(missing.outcome, PlacementLookupOutcome::Missing));
    assert!(missing.resources_read <= 1 && missing.read_bytes <= grant);

    // The requests here are explicit readers of their captured snapshots. The viewer
    // separately rejects delivery of those results to a superseding session.
    let grant = delayed_base.read_bound();
    assert!(matches!(
        delayed_base.read(grant).unwrap().outcome,
        PlacementLookupOutcome::Found(placement) if placement == row("id-0000", 1.)
    ));
    assert_lookup_row(&moved_lookup, &moved_oracle, &moved_row, 1);
    assert_lookup_row(&moved_lookup, &moved_oracle, &row("id-1024", 1.), 2);
}

#[test]
fn cold_lookup_scopes_equal_local_ids_by_space() {
    let temp = tempfile::tempdir().unwrap();
    let (world, mut coast) = records();
    let mut world = (*world).clone();
    world.test_edit(|header, _| {
        header.spaces.push(Space {
            id: "inland".into(),
            scene: "world/inland.json".into(),
            bounds: header.spaces[0].bounds,
        })
    });
    coast.placements = vec![row("shared", 1.)];
    let inland = SpaceScene {
        space: "inland".into(),
        placements: vec![row("shared", 701.)],
        ..coast.clone()
    };
    let assets = Vfs::new(vec![layer(
        temp.path(),
        &[
            (
                crate::WORLD_INDEX_KEY,
                encode(world.header().as_ref()).unwrap(),
            ),
            (&world.spaces[0].scene, encode(&coast).unwrap()),
            (&world.spaces[1].scene, encode(&inland).unwrap()),
        ],
    )]);
    let source = load_test_world(&assets, 1 << 20).unwrap().with_lookup();
    for scene in [coast, inland] {
        let resolved = source
            .resolve(
                &scene.space,
                &assets,
                &temp.path().join("cache"),
                limits(1 << 21),
                || true,
            )
            .unwrap();
        let lookup = resolved.open_lookup(1 << 20).unwrap().unwrap();
        assert_lookup_row(
            &lookup,
            &effective_rows(&resolved.pages),
            &scene.placements[0],
            2,
        );
    }
}

#[test]
fn cold_lookup_rejects_denied_reads_and_damaged_snapshot_shards() {
    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.placements = vec![row("one", 1.)];
    let assets = ordinary(&temp.path().join("source"), &world, &scene);
    let cache = temp.path().join("cache");
    let source = load_test_world(&assets, 1 << 20).unwrap();
    let unindexed = source
        .resolve("coast", &assets, &cache, limits(1 << 21), || true)
        .unwrap();
    assert!(unindexed.open_lookup(1 << 20).unwrap().is_none());
    let source = source.with_lookup();
    let resolved = source
        .resolve("coast", &assets, &cache, limits(1 << 21), || true)
        .unwrap();
    let lookup = resolved.open_lookup(1 << 20).unwrap().unwrap();
    assert!(matches!(
        lookup.prepare("one").unwrap().read(0),
        Err(WorldError::ReadGrant { .. })
    ));
    let directory = fs::read_dir(cache).unwrap().next().unwrap().unwrap().path();
    let bodies = packed(&directory).unwrap();
    let prefix = space_prefix(&world.id, "coast");
    let bucket = blake3::hash(b"one").as_bytes()[0];
    let canonical_page = resolved.pages.page_key(resolved.pages.pages()[0].id);
    let page_suffix = canonical_page.strip_prefix(prefix.as_str()).unwrap();
    for key in [
        format!("{prefix}/canonical/ids-{bucket:02x}.json"),
        format!("{prefix}/canonical{page_suffix}"),
    ] {
        let payload = bodies.read(&key).unwrap();
        let (path, mut shard, offset) = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "raw"))
            .find_map(|path| {
                let bytes = fs::read(&path).unwrap();
                let offset = bytes
                    .windows(payload.len())
                    .position(|part| part == payload.as_slice())?;
                Some((path, bytes, offset))
            })
            .unwrap();
        shard[offset] ^= 0x80;
        fs::write(&path, &shard).unwrap();
        let request = lookup.prepare("one").unwrap();
        let grant = request.read_bound();
        let Err(WorldError::Io {
            key: rejected,
            source,
        }) = request.read(grant)
        else {
            panic!("lookup did not report an I/O error for damaged {key}");
        };
        assert_eq!(rejected, key);
        assert_eq!(source.kind(), io::ErrorKind::InvalidData);
        shard[offset] ^= 0x80;
        fs::write(&path, &shard).unwrap();
    }
    assert_lookup_row(
        &lookup,
        &effective_rows(&resolved.pages),
        &scene.placements[0],
        2,
    );
}

#[test]
fn cold_lookup_snapshot_excludes_mutable_loose_overrides() {
    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.placements = vec![row("one", 1.)];
    let assets = ordinary(&temp.path().join("source"), &world, &scene);
    let override_root = temp.path().join("override");
    let pack_path = temp.path().join("override-pack");
    let cache = temp.path().join("cache");
    let override_vfs = |x| {
        mods(
            &override_root,
            vec![(
                "one",
                PlacementOverride::Put {
                    placement: row("one", x),
                },
            )],
        )
        .0
    };
    let loose = override_vfs(600.);
    mundus_vfs::publish(&loose, &pack_path).unwrap();
    let old_mounts = Vfs::new(vec![Mount::packed(&pack_path).unwrap()]);
    let source = load_test_world(&assets, 1 << 20).unwrap().with_lookup();
    let old = source
        .resolve("coast", &old_mounts, &cache, limits(1 << 21), || true)
        .unwrap();
    let lookup = old.open_lookup(1 << 20).unwrap().unwrap();
    let pending = lookup.prepare("one").unwrap();
    let changed = override_vfs(700.);
    let default_mount = Mount::packed(&pack_path).unwrap();
    let loose_mount = Mount::loose(&override_root).unwrap();
    let mixed = Vfs::new(vec![default_mount, loose_mount.clone()]);
    let override_key = key(&world.id, "coast", "one").unwrap();
    let old_body = old_mounts.read(&override_key).unwrap();
    let loose_body = loose.read(&override_key).unwrap();
    assert_eq!(loose_body.len(), old_body.len());
    assert_ne!(loose_body, old_body);
    assert_eq!(mixed.read(&override_key).unwrap(), loose_body);
    let mixed_assets = Vfs::new(vec![
        Mount::packed(&temp.path().join("source/pack")).unwrap(),
        loose_mount,
    ]);
    assert!(load_test_world(&mixed_assets, 1 << 20).is_err());
    assert!(matches!(
        source.resolve("coast", &mixed, &cache, limits(1 << 21), || true),
        Err(WorldError::Io { source, .. }) if source.kind() == io::ErrorKind::InvalidInput
    ));

    mundus_vfs::publish(&changed, &pack_path).unwrap();
    let new_mounts = Vfs::new(vec![Mount::packed(&pack_path).unwrap()]);
    let new = source
        .resolve("coast", &new_mounts, &cache, limits(1 << 21), || true)
        .unwrap();
    let new_lookup = new.open_lookup(1 << 20).unwrap().unwrap();
    assert_lookup_row(
        &new_lookup,
        &effective_rows(&new.pages),
        &row("one", 700.),
        1,
    );
    let grant = pending.read_bound();
    assert!(matches!(
        pending.read(grant).unwrap().outcome,
        PlacementLookupOutcome::Found(placement) if placement == row("one", 600.)
    ));
}
