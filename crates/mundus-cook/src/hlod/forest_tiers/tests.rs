use super::*;

const COASTAL: &[u8] =
    include_bytes!("../../../../../data/coastal-forest-tiers/settings/forest-tiers.json");

pub(super) fn packed_portal_forest_sources(
    root: &std::path::Path,
) -> (
    PlacementPages,
    PlacementPages,
    crate::hlod::forest_packets::ForestPacketPolicy,
    ForestTierPolicy,
) {
    use std::io::Write;

    use mundus_vfs::Mount;
    use mundus_world::hlod::forest_canopy::FOREST_CANOPY_RECIPE_KEY;

    use crate::hlod::forest_packets::tests::packed_forest_fixture_at_height;

    const GEOMETRY: &str = "settings/forest-far-lods.json";
    let first = root.join("first");
    let second = root.join("second");
    let (_, _, lower) = packed_forest_fixture_at_height(&first, 0.9, true);
    let (_, _, second_lower) = packed_forest_fixture_at_height(&second, 2.0, true);
    assert_eq!(lower.target(), second_lower.target());

    let mut tiers: serde_json::Value = serde_json::from_slice(COASTAL).unwrap();
    tiers["world"] = "portal-lab".into();
    tiers["space"] = "courtyard".into();
    tiers["startup_nodes"] = serde_json::json!([]);
    let tiers = serde_json::to_vec(&tiers).unwrap();
    let mut geometry: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../../../data/coastal-forest-lods/settings/forest-far-lods.json"
    ))
    .unwrap();
    geometry["world"] = "portal-lab".into();
    geometry["assets"] = serde_json::json!([{ "base": "sculpture", "components": [6,4,2] }]);
    let geometry = serde_json::to_vec(&geometry).unwrap();
    let category = br#"{"version":1,"world":"portal-lab","categories":[{"id":"forest-tree","mesh_ids":["sculpture"]}]}"#;
    let recipe =
        include_bytes!("../../../../../data/coastal-forest-canopy/settings/forest-canopy.json");
    let settings = root.join("settings-stage");
    for (key, body) in [
        (GEOMETRY, geometry.as_slice()),
        (POLICY_KEY, tiers.as_slice()),
        (&LodCategories::key("portal-lab"), category.as_slice()),
        (FOREST_CANOPY_RECIPE_KEY, recipe.as_slice()),
    ] {
        crate::staged_file(&settings, key)
            .unwrap()
            .write_all(body)
            .unwrap();
    }
    let settings_pack = root.join("settings");
    mundus_vfs::publish(
        &Vfs::new(vec![Mount::loose(&settings).unwrap()]),
        &settings_pack,
    )
    .unwrap();
    let first = Mount::packed(&first.join("packed")).unwrap();
    let second = Mount::packed(&second.join("packed")).unwrap();
    let settings = Mount::packed(&settings_pack).unwrap();
    let geometry = root.join("geometry");
    crate::mesh::forest_lods::cook(
        &Vfs::new(vec![first.clone(), settings.clone()]),
        GEOMETRY,
        &geometry,
    )
    .unwrap();
    let geometry = Mount::packed(&geometry).unwrap();
    let pages = |base| {
        let vfs = Vfs::new(vec![base, settings.clone(), geometry.clone()]);
        let world = Arc::new(
            mundus_world::WorldIndex::from_bytes(&vfs.read(mundus_world::WORLD_INDEX_KEY).unwrap())
                .unwrap(),
        );
        let world = crate::records::cooked_world_view(&vfs, &world).unwrap();
        PlacementPages::read(&vfs, world, "courtyard").unwrap()
    };
    let first = pages(first);
    let second = pages(second);
    assert_ne!(first.index_fingerprint(), second.index_fingerprint());
    let unchanged = |pages: &PlacementPages| {
        let page = pages
            .pages()
            .iter()
            .find(|page| page.id.cell == [0, 0])
            .unwrap();
        pages.page_fingerprint(page.id, 0).unwrap().fingerprint
    };
    assert_eq!(unchanged(&first), unchanged(&second));
    (
        first,
        second,
        lower,
        ForestTierPolicy::from_bytes(&tiers).unwrap(),
    )
}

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
fn mounted_slab_import_recovers_after_competing_lower_publication() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use mundus_vfs::Mount;
    use mundus_world::hlod::donors::DonorResolver;

    use crate::hlod::forest_packets;
    use crate::hlod::forest_preprocess::{ForestPreprocess, ForestPreprocessOptions};

    let temp = tempfile::tempdir().unwrap();
    let (pages, competing, lower, upper) = packed_portal_forest_sources(temp.path());
    let mounted_pack = temp.path().join("cooked-lower");
    let output = temp.path().join("imported-lower");
    let node = HlodNode::new(HlodLevel::Cell256, [-1, 0]).unwrap();
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    forest_packets::reconcile(
        &pages,
        &lower,
        &[node],
        &mounted_pack,
        request,
        || true,
        || true,
    )
    .unwrap();
    let (_, world) = pages.source();
    let mounted_assets = Vfs::new(
        [
            temp.path().join("first/packed"),
            temp.path().join("settings"),
            temp.path().join("geometry"),
            mounted_pack,
        ]
        .iter()
        .map(|path| Mount::packed(path).unwrap())
        .collect(),
    );
    let pages = PlacementPages::read(&mounted_assets, world.clone(), "courtyard").unwrap();
    let (assets, world) = pages.source();
    let resolver = DonorResolver::new(assets, world);
    let source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe: lower.node_packet_recipe(),
    };
    let mounted = NodePacketReader::new(
        mounted_assets.clone(),
        lower.target().clone(),
        lower.publication_grant(),
    )
    .unwrap();
    let expected = mounted
        .reopen_tier_slab(
            source,
            node,
            request,
            lower.node_packet_read_grant(),
            |_| Some(source.recipe.donor.tier as usize),
        )
        .unwrap()
        .unwrap();
    assert!(!mounted.has_tier(node));
    let superseded = AtomicBool::new(false);
    let current = || {
        let index = std::fs::read(output.join("active.idx")).unwrap_or_default();
        if index
            .windows(b"/node-packets/256/-1/0/receipt.json".len())
            .any(|key| key == b"/node-packets/256/-1/0/receipt.json")
            && !superseded.swap(true, Ordering::Relaxed)
        {
            let report = forest_packets::reconcile_with_retention(
                &competing,
                &lower,
                &[node],
                &output,
                HlodRequest {
                    source_generation: 2,
                    ..request
                },
                Some(node),
                || true,
                || true,
            )
            .unwrap();
            assert_ne!(report.retained.unwrap().slab.receipt(), expected.receipt());
        }
        true
    };
    let preprocess = ForestPreprocess::validate(
        &pages,
        &lower,
        &upper,
        &output,
        ForestPreprocessOptions {
            canopy: false,
            visual: false,
            host_budget_bytes: 0,
            selected: Some(node),
        },
        &current,
    )
    .unwrap();
    let report = preprocess.generate(request, &current);
    assert!(superseded.load(Ordering::Relaxed));
    let report = report.unwrap();
    assert_eq!(report.stats.publication_retries, 1);
    assert_eq!(report.stats.regenerated_slabs, 0);
    let (window, tier) = report.window.unwrap();
    assert_eq!(window.slabs[&node].receipt(), expected.receipt());
    assert_eq!(tier.request, request);
}

#[test]
fn scoped_canopy_catalogue_repairs_a_replaced_tier() {
    use mundus_world::hlod::donors::DonorResolver;
    use mundus_world::hlod::service::HlodProductService;

    use crate::hlod::forest_preprocess::{ForestPreprocess, ForestPreprocessOptions};

    let temp = tempfile::tempdir().unwrap();
    let (pages, competing, lower, upper) = packed_portal_forest_sources(temp.path());
    let output = temp.path().join("scoped-canopy");
    let node = HlodNode::new(HlodLevel::Cell256, [-1, 0]).unwrap();
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let current = || true;
    let prepare = |pages, canopy| {
        ForestPreprocess::validate(
            pages,
            &lower,
            &upper,
            &output,
            ForestPreprocessOptions {
                canopy,
                visual: false,
                host_budget_bytes: 0,
                selected: Some(node),
            },
            &current,
        )
        .unwrap()
    };
    let a = prepare(&pages, true)
        .generate_with_publication(request, &current, || {
            let b = prepare(&competing, true)
                .generate(
                    HlodRequest {
                        source_generation: 2,
                        ..request
                    },
                    &current,
                )
                .unwrap();
            assert!(b.window.is_some());
        })
        .unwrap();
    let (_, tier) = a.window.unwrap();
    let (assets, world) = pages.source();
    let resolver = DonorResolver::new(assets, world);
    let source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe: lower.node_packet_recipe(),
    };
    let active = HlodProductService::open_node_packets(
        &output,
        lower.target().clone(),
        upper.publication_grant(lower.publication_grant()),
    )
    .unwrap();
    assert!(
        active
            .reopen_tier(source, &tier.plans[&node], upper.node_tier_grant())
            .unwrap()
            .is_some()
    );
    assert_eq!(a.stats.repaired_windows, 1);
}

#[test]
fn upper_forest_work_retries_after_a_competing_lower_publication() {
    use mundus_world::hlod::donors::DonorResolver;
    use mundus_world::hlod::service::HlodProductService;

    use crate::hlod::forest_packets;

    let temp = tempfile::tempdir().unwrap();
    let (pages, competing_pages, lower, upper) = packed_portal_forest_sources(temp.path());
    let output = temp.path().join("derived-upper");
    let node = HlodNode::new(HlodLevel::Cell256, [-1, 0]).unwrap();
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let competing_request = HlodRequest {
        source_generation: 2,
        sequence: 1,
    };
    let request_lower = |pages, request| {
        forest_packets::reconcile_with_retention(
            pages,
            &lower,
            &[node],
            &output,
            request,
            Some(node),
            || true,
            || true,
        )
        .unwrap()
        .retained
        .unwrap()
        .slab
    };
    let (assets, world) = pages.source();
    let resolver = DonorResolver::new(assets, world);
    let source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe: lower.node_packet_recipe(),
    };
    let open = || {
        HlodProductService::open_node_packets(
            &output,
            lower.target().clone(),
            upper.publication_grant(lower.publication_grant()),
        )
    };
    let build = |slab| {
        let mut work = ForestTierWork::start(&upper, source, [node], request)
            .unwrap()
            .unwrap();
        let slabs = BTreeMap::from([(node, slab)]);
        assert_eq!(
            work.advance(&open().unwrap(), &slabs, || true).unwrap(),
            ForestTierProgress::Ready
        );
        work
    };

    let ready = build(request_lower(&pages, request));
    let competing = request_lower(&competing_pages, competing_request);
    assert!(competing.packet().matches_request(competing_request));
    let competing_catalogue = open().unwrap().catalog_digest();
    let Err(error) = ready.publish(open, || true, || true) else {
        panic!("published an upper tier after its validated lower slab was replaced");
    };
    assert!(error.is_publication_conflict(), "{error:?}");
    assert_eq!(open().unwrap().catalog_digest(), competing_catalogue);

    let recovered = build(request_lower(&pages, request))
        .publish(open, || true, || true)
        .unwrap();
    assert_eq!(recovered.request, request);
    assert!(
        open()
            .unwrap()
            .reopen_tier(source, &recovered.plans[&node], upper.node_tier_grant())
            .unwrap()
            .is_some()
    );

    request_lower(&competing_pages, competing_request);
    let latest = open().unwrap();
    assert_ne!(latest.catalog_digest(), recovered.reader.catalog_digest());
    assert!(
        latest
            .reopen_tier(source, &recovered.plans[&node], upper.node_tier_grant())
            .unwrap()
            .is_none()
    );
    assert!(
        recovered
            .reader
            .reopen_tier(source, &recovered.plans[&node], upper.node_tier_grant())
            .unwrap()
            .is_some()
    );
}

#[test]
#[ignore = "requires a Coastal pack with current forest products via MUNDUS_COASTAL_INPUTS"]
fn coastal_tiers_cook_once_and_reopen_from_the_canonical_store() {
    use std::path::PathBuf;

    use mundus_vfs::{Mount, publish};
    use mundus_world::hlod::donors::DonorResolver;
    use mundus_world::hlod::node_packet::NodeChildMembership;
    use mundus_world::hlod::service::HlodProductService;
    use mundus_world::{PlacementPages, WORLD_INDEX_KEY, WorldIndex};

    use crate::hlod::forest_packets::{self, ForestPacketPolicy};

    let root = PathBuf::from(
        std::env::var_os("MUNDUS_COASTAL_INPUTS").expect("Coastal fixture directory"),
    );
    let code = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let temp = tempfile::tempdir().unwrap();
    let mut mounts = vec![Mount::packed(&root.join("world-pack")).unwrap()];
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
    let vfs = Vfs::new(mounts);
    let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let world = crate::records::cooked_world_view(&vfs, &world).unwrap();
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
