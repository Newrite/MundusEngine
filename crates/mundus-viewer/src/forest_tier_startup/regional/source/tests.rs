use std::{fs, io::Write, path::Path};

use mundus_vfs::{Mount, Vfs};
use mundus_world::{WORLD_INDEX_KEY, WorldIndex};
use serde_json::Value;

use super::*;

#[test]
#[ignore = "requires a packed Coastal canopy launch and cache"]
fn repaired_canopy_snapshot_retries_failed_and_pending_reads() {
    let (pages, policy, archive_root, archive) = coastal_canopy_fixture();
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new();
    crate::memory::install(&mut app, Default::default());
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Shadow, BackingKind::Dedicated);
    IoTaskPool::get_or_init(|| bevy::tasks::TaskPoolBuilder::new().num_threads(1).build());
    let target = policy.target();
    let key = format!(
        "hlod/{}/{}/{}/canopy-catalogue.json",
        target.world, target.space, target.profile
    );
    let mut record: Value = serde_json::from_slice(&archive.read(&key).unwrap()).unwrap();
    let store = |path: &Path| {
        HlodProductService::open_node_packets(path, target.clone(), policy.publication_grant())
            .unwrap()
    };
    let open = |path: &Path, revision| {
        load(
            pages.clone(),
            revision,
            &policy,
            store(path),
            account.clone(),
        )
        .unwrap()
        .unwrap()
    };

    // Use one authenticated region. Publish it to two independent stores so
    // the old snapshot can retain a bad location after the current one is healthy.
    let resolver = DonorResolver::new(pages.source().0, pages.source().1);
    let original = store(&archive_root);
    let source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe: policy.node_packet_recipe(),
    };
    let products = original
        .canopy_catalogue(source, original.canopy_catalogue_bytes().unwrap().unwrap())
        .unwrap()
        .unwrap();
    let product = &products.regions()[0];
    let address = &product.mesh.key;
    let bytes = archive.read(address).unwrap();
    let regions = record["regions"].as_array_mut().unwrap();
    regions.retain(|region| region["mesh"]["key"].as_str() == Some(address.as_str()));
    assert_eq!(regions.len(), 1);
    let json = serde_json::to_vec(&record).unwrap();
    let staged = temp.path().join("staged");
    for (key, data) in [(&key, &json), (address, &bytes)] {
        mundus_cook::staged_file(&staged, key)
            .unwrap()
            .write_all(data)
            .unwrap();
    }
    let staged = Vfs::new(vec![Mount::loose(&staged).unwrap()]);
    let old = temp.path().join("old");
    let repaired = temp.path().join("repaired");
    mundus_vfs::publish(&staged, &old).unwrap();
    mundus_vfs::publish(&staged, &repaired).unwrap();

    let before = open(&old, 1);
    corrupt_body(&old, &bytes);
    let now = Instant::now();
    let mut owner = RegionalCanopies::new(account.clone(), now);
    let read = |snapshot: &Catalogue| {
        prepare(&snapshot.store, &snapshot.products.regions()[0], &account).unwrap()
    };
    assert!(block_on(read(&before)).is_err());
    let pending = read(&before);
    let entry = |body| Entry {
        body,
        receipt: Arc::default(),
        lead: CanopyLead::new(now),
        used: 0,
        stock: StockRoster::default(),
    };
    owner.publish_catalogue(before);
    owner.entries.insert(0, entry(Body::Failed));
    owner.publish_catalogue(open(&repaired, 2));
    let stale_failure = owner.entries.contains_key(&0);
    owner.entries.insert(0, entry(Body::Reading(pending)));
    owner.reads.push(0);
    owner.publish_catalogue(open(&repaired, 3));
    assert!(
        !stale_failure,
        "a failed read belongs to the previous store snapshot"
    );
    assert!(
        !owner.entries.contains_key(&0),
        "an in-flight read still owns the previous store"
    );
    assert!(owner.reads.is_empty());
    let mesh = block_on(read(owner.catalogue.as_deref().unwrap())).unwrap();
    let ready = entry(Body::Ready {
        mesh: mesh.clone(),
        upload_reclaimed: false,
    });
    let receipt = ready.receipt.clone();
    owner.entries.insert(0, ready);
    owner.publish_catalogue(open(&repaired, 4));
    let retained = &owner.entries[&0];
    assert!(
        matches!(&retained.body, Body::Ready { mesh: backing, .. } if Arc::ptr_eq(&mesh, backing))
    );
    assert!(Arc::ptr_eq(&retained.receipt, &receipt));
}

fn coastal_canopy_fixture() -> (Arc<PlacementPages>, ForestPacketPolicy, PathBuf, Vfs) {
    let launch = std::env::var_os("MUNDUS_TEST_CANOPY_LAUNCH")
        .expect("set MUNDUS_TEST_CANOPY_LAUNCH to the packed Coastal ordinary-C3 launch.json");
    let launch: Value = serde_json::from_slice(&fs::read(launch).unwrap()).unwrap();
    let args = launch["args"].as_array().unwrap();
    let vfs = Vfs::new(
        args.windows(2)
            .filter_map(|args| {
                (args[0].as_str() == Some("--pack"))
                    .then(|| Mount::packed(Path::new(args[1].as_str().unwrap())).unwrap())
            })
            .collect(),
    );
    let output = args
        .windows(2)
        .find(|args| args[0].as_str() == Some("--hlod-cache"))
        .unwrap();
    let index = launch["application_cache_before"]
        .as_object()
        .unwrap()
        .keys()
        .find(|key| key.ends_with("forest-node-packets/active.idx"))
        .unwrap();
    let output = Path::new(output[1].as_str().unwrap())
        .join(index)
        .parent()
        .unwrap()
        .to_owned();
    let archive = Vfs::new(vec![Mount::packed(&output).unwrap()]);
    let header = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let world = crate::test_content::world(&vfs, header);
    let policy = ForestPacketPolicy::read_optional(&vfs).unwrap().unwrap();
    let pages = Arc::new(PlacementPages::read(&vfs, world, &policy.target().space).unwrap());
    (pages, policy, output, archive)
}

fn corrupt_body(pack: &Path, body: &[u8]) {
    let (shard, mut data, offset) = fs::read_dir(pack)
        .unwrap()
        .find_map(|entry| {
            let shard = entry.unwrap().path();
            if !shard.extension().is_some_and(|ext| ext == "raw") {
                return None;
            }
            let data = fs::read(&shard).unwrap();
            let offset = data
                .windows(body.len())
                .position(|candidate| candidate == body)?;
            Some((shard, data, offset))
        })
        .expect("published physical canopy body");
    data[offset + body.len() / 2] ^= 1;
    fs::write(shard, data).unwrap();
}
