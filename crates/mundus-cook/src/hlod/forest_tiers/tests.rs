use super::*;

const COASTAL: &[u8] =
    include_bytes!("../../../../../data/coastal-forest-tiers/settings/forest-tiers.json");

#[test]
fn absent_tier_policy_leaves_the_canonical_startup_route_available() {
    assert!(
        ForestTierPolicy::read_optional(&Vfs::new(vec![]))
            .unwrap()
            .is_none()
    );
}

#[test]
fn coastal_policy_expands_the_exact_local_closure_in_dependency_order() {
    let policy = ForestTierPolicy::from_bytes(COASTAL).unwrap();
    assert_eq!(
        policy
            .startup_nodes()
            .iter()
            .map(|node| (node.level().width_meters(), node.xz()))
            .collect::<Vec<_>>(),
        [(256, [33, 19]), (512, [16, 9]), (1024, [8, 4]),]
    );
    let closure = local_closure(policy.startup_nodes().iter().copied(), 21).unwrap();
    assert_eq!(closure.len(), 21);
    assert_eq!(
        closure
            .iter()
            .filter(|node| node.level() == HlodLevel::Cell256)
            .count(),
        16
    );
    assert_eq!(closure.last(), policy.startup_nodes().last());
    for &node in &closure[16..] {
        assert!(
            node.children()
                .unwrap()
                .into_iter()
                .all(|child| child < node && closure.binary_search(&child).is_ok())
        );
    }
    assert!(local_closure(policy.startup_nodes().iter().copied(), 20).is_err());
    assert!(matches!(
        ForestTierPolicy::from_bytes(br#"{"version":0}"#),
        Err(WorldError::Version { expected: 1, .. })
    ));
}

#[test]
fn a_move_marks_both_paths_and_coalesces_shared_ancestors() {
    let old = ForestTierPolicy::affected_tiers([33, 19]).unwrap();
    let new = ForestTierPolicy::affected_tiers([34, 20]).unwrap();
    assert_eq!(old.map(HlodNode::xz), [[33, 19], [16, 9], [8, 4]]);
    assert_eq!(new.map(HlodNode::xz), [[34, 20], [17, 10], [8, 5]]);
    assert_eq!(old.into_iter().chain(new).collect::<BTreeSet<_>>().len(), 6);
    let old = ForestTierPolicy::affected_tiers([-2, -2]).unwrap();
    let new = ForestTierPolicy::affected_tiers([-1, -1]).unwrap();
    assert_eq!(old.map(HlodNode::xz), [[-2, -2], [-1, -1], [-1, -1]]);
    assert_eq!(old.into_iter().chain(new).collect::<BTreeSet<_>>().len(), 4);
}

#[test]
#[ignore = "requires the Coastal packs and the native far-geometry pack"]
fn coastal_tiers_cook_once_and_reopen_from_the_canonical_store() {
    use std::path::PathBuf;

    use mundus_vfs::{Mount, publish};
    use mundus_world::hlod::donors::DonorResolver;
    use mundus_world::hlod::node_packet::NodeChildMembership;
    use mundus_world::hlod::service::HlodProductService;
    use mundus_world::{PlacementPages, WORLD_INDEX_KEY, WorldIndex};

    use crate::hlod::forest_packets::{self, ForestPacketPolicy};

    let root = PathBuf::from(std::env::var_os("MUNDUS_COASTAL_INPUTS").expect("MundusEngine root"));
    let far = PathBuf::from(
        std::env::var_os("MUNDUS_FOREST_FAR_PACK").expect("native far-geometry pack"),
    );
    let code = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let temp = tempfile::tempdir().unwrap();
    let mut mounts: Vec<_> = [
        "target/cooked-placement-pages/coastal-pack",
        "artifacts/rtgi-120/far-sun-runtime/spawn-pack",
        "artifacts/rtgi-120/sun-horizon-wide/union-pack",
        "artifacts/lighting/recovery/resume-v2/main-lod-census/forest-cec9d88/forest-startup-inputs/policy-pack",
    ].into_iter().map(|path| Mount::packed(&root.join(path)).unwrap()).collect();
    for data in [
        "coastal-lod-categories",
        "coastal-forest-lods",
        "coastal-forest-tiers",
    ] {
        let output = temp.path().join(data);
        let loose = Mount::loose(&code.join("data").join(data)).unwrap();
        publish(&Vfs::new(vec![loose]), &output).unwrap();
        mounts.push(Mount::packed(&output).unwrap());
    }
    mounts.push(Mount::packed(&far).unwrap());
    let vfs = Vfs::new(mounts);
    let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let lower = ForestPacketPolicy::read_optional(&vfs).unwrap().unwrap();
    let policy = ForestTierPolicy::read(&vfs, POLICY_KEY).unwrap();
    let pages = PlacementPages::read(&vfs, world.clone(), &lower.target().space).unwrap();
    let (assets, verified_world) = pages.source();
    let resolver = DonorResolver::new(assets, verified_world);
    let source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe: lower.node_packet_recipe(),
    };
    let fence = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let begin = || {
        ForestTierWork::start(
            &policy,
            source,
            policy.startup_nodes().iter().copied(),
            fence,
        )
        .unwrap()
        .unwrap()
    };
    let cache = temp.path().join("forest-node-packets");
    let open = || {
        HlodProductService::open_node_packets(
            &cache,
            lower.target().clone(),
            policy.publication_grant(lower.publication_grant()),
        )
    };
    let mut work = begin();
    let mut slabs = BTreeMap::new();
    let first = work.required_slabs()[0];
    assert_eq!(
        work.advance(&open().unwrap(), &slabs, || true).unwrap(),
        ForestTierProgress::WaitingForSlab(first)
    );

    // Keep the existing lower source I/O grant while filling this scoped test.
    for &node in work.required_slabs() {
        forest_packets::reconcile(&pages, &lower, &[node], &cache, fence, || true, || true)
            .unwrap();
    }
    let canonical = open().unwrap();
    for &node in work.required_slabs() {
        let slab = canonical
            .reopen_tier_slab(source, node, fence, lower.node_packet_read_grant(), |_| {
                Some(FOREST_SOURCE_LOD)
            })
            .unwrap()
            .unwrap();
        slabs.insert(node, Arc::new(slab));
    }
    assert_eq!(
        work.advance(&canonical, &slabs, || true).unwrap(),
        ForestTierProgress::More
    );
    while work.advance(&canonical, &slabs, || true).unwrap() == ForestTierProgress::More {}
    let report = work.publish(open, || true, || true).unwrap();
    assert_eq!(
        (report.warm, report.plans.len(), report.planned_rows),
        (0, 21, 40254)
    );
    assert_eq!(report.publication.unwrap().entries.written_entries, 22);
    for (&node, expected) in policy.startup_nodes().iter().zip([1702, 4614, 13418]) {
        let plan = &report.plans[&node];
        assert!(
            matches!(plan.membership(), NodeChildMembership::Members { rows, .. } if rows.get() == expected)
        );
        println!(
            "forest tier {} {:?}: {expected} rows, {} bindings",
            node.level().width_meters(),
            node.xz(),
            plan.draws().len()
        );
    }

    let mut warm = begin();
    let published = open().unwrap();
    while warm.advance(&published, &slabs, || true).unwrap() == ForestTierProgress::More {}
    let receipt = warm.publish(open, || true, || true).unwrap();
    assert_eq!(receipt.warm, 21);
    assert!(receipt.publication.is_none());

    let mut expired = begin();
    assert_eq!(
        expired.advance(&published, &slabs, || false).unwrap(),
        ForestTierProgress::Cancelled
    );
    assert!(expired.publish(open, || true, || true).is_err());
}
