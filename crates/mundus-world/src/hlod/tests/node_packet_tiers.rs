use std::cell::Cell;
use std::num::NonZeroU32;

use super::*;
use crate::hlod::donors::{DonorRecipe, DonorResolver};
use crate::hlod::node_packet::codec::{
    NodePacketReadGrant, NodePacketSource, PreparedNodeBindings,
};
use crate::hlod::node_packet::tier::{
    NodeTierBinding, NodeTierGrant, NodeTierInputs, NodeTierPayload, NodeTierPlan, NodeTierVariant,
};
use crate::hlod::node_packet::{
    NodeChildMembership, NodePacket, NodePacketGrant, NodePacketRecipe,
};
use crate::hlod::service::node_packet::NodePacketReader;
use crate::hlod::service::{HlodProductService, HlodProductTarget, HlodPublicationGrant};

const TIER_GRANT: NodeTierGrant = NodeTierGrant {
    max_rows: 8,
    max_runs: 8,
    record_bytes: 16 << 10,
};
const ROW_GRANT: NodePacketReadGrant = NodePacketReadGrant {
    product_bytes: 16 << 10,
    working_bytes: 32 << 10,
    max_rows: 8,
};

fn snapshot(
    directory: &Path,
    name: &str,
    rows: Vec<Placement>,
    world: &Arc<NativeWorld>,
    mesh_z: f32,
) -> PlacementPages {
    let mut bodies = records(world, scene(rows));
    bodies.insert(MODEL.into(), model(mesh_z));
    let source = Vfs::new(vec![pack(directory, name, &bodies)]);
    PlacementPages::read(&source, world.clone(), SPACE).unwrap()
}

fn children_of<'a>(node: HlodNode, plans: &'a [NodeTierPlan]) -> [&'a NodeTierPlan; 4] {
    node.children()
        .unwrap()
        .map(|child| plans.iter().find(|plan| plan.node() == child).unwrap())
}

fn rows_in(plan: &NodeTierPlan) -> usize {
    plan.draws()
        .iter()
        .flat_map(|draw| &draw.runs)
        .map(|run| run.rows.len())
        .sum()
}

#[test]
fn forest_tiers_share_exact_rows_and_publish_one_current_cut() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("derived");
    let world = world();
    let rows = vec![
        forest_placement("west-tree", "tree", [-900.0, -900.0]),
        forest_placement("south-tree", "tree", [-660.0, -370.0]),
        forest_placement("east-tree", "tree", [-240.0, -300.0]),
    ];
    let pages = snapshot(directory.path(), "ordinary", rows.clone(), &world, 0.25);
    let resolver = DonorResolver::new(pages.source().0, &world);
    let bases = forest_bases(&["tree"]);
    let recipe = NodePacketRecipe {
        donor: DonorRecipe {
            name: "tier-test",
            version: 1,
            profile: "test",
            tier: 0,
        },
        bases: &bases,
    };
    let source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe,
    };
    let target = HlodProductTarget {
        world: world.id.clone(),
        space: SPACE.into(),
        profile: "tiers".into(),
        recipe: [7; 32],
    };
    let publication_grant = HlodPublicationGrant {
        metadata_bytes: 192 << 10,
        product_bytes: 16 << 10,
        staged_product_bytes: 64 << 10,
        write_bytes: 384 << 10,
    };
    let open = || {
        HlodProductService::open_node_packets(&output, target.clone(), publication_grant).unwrap()
    };
    let current = request(2);
    let root = HlodNode::new(HlodLevel::Cell1024, [-1, -1]).unwrap();
    let middle = root.children().unwrap();
    let lower = middle
        .into_iter()
        .flat_map(|node| node.children().unwrap())
        .collect::<Vec<_>>();
    let lod = |_: &str| Some(0);
    let initial = open();
    let mut batch = initial
        .prepare_batch(source, current, lower.iter().copied())
        .unwrap();
    while batch.pending() != 0 {
        batch
            .advance(
                3,
                lod,
                || true,
                |node| {
                    NodePacket::build(
                        &pages,
                        &resolver,
                        node,
                        current,
                        recipe,
                        lod,
                        NodePacketGrant {
                            shard_reads: &mut HlodReadBudget::new(16 << 10),
                            max_rows: 8,
                        },
                    )
                },
            )
            .unwrap();
    }
    batch
        .finish()
        .unwrap()
        .publish_if_current(current, || true)
        .unwrap();

    let store = open();
    let slabs = lower
        .into_iter()
        .map(|node| {
            store
                .reopen_tier_slab(source, node, current, ROW_GRANT, lod)
                .unwrap()
                .unwrap()
        })
        .map(Arc::new)
        .collect::<Vec<_>>();
    let source_binding = slabs
        .iter()
        .find_map(|slab| slab.packet().buckets().first())
        .unwrap();
    let binding = |base: &str, level: HlodLevel| {
        assert_eq!(base, "tree");
        let tier = match level {
            HlodLevel::Cell256 => 0,
            HlodLevel::Cell512 => 1,
            HlodLevel::Cell1024 => 2,
            HlodLevel::Cell128 => unreachable!(),
        };
        Some(NodeTierVariant {
            binding: NodeTierBinding {
                mesh: "derived-tree".into(),
                variant_lod: u32::from(tier),
                mesh_body: NodeTierPayload {
                    len: 96,
                    digest: [tier; 32],
                },
                material: source_binding.material_fingerprint,
                indices: NonZeroU32::new(3).unwrap(),
            },
            local_bounds: source_binding.mesh.bounds,
        })
    };
    let fine = slabs
        .iter()
        .map(|slab| {
            NodeTierPlan::build(
                slab.packet().parent(),
                current,
                NodeTierInputs::Slab(slab),
                TIER_GRANT,
                binding,
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        fine.iter()
            .filter(|plan| plan.membership() == NodeChildMembership::Empty)
            .count(),
        13
    );
    let coarser = middle.map(|node| {
        let children = children_of(node, &fine);
        let local = slabs
            .iter()
            .filter(|slab| slab.packet().parent().parent() == Some(node))
            .map(Arc::as_ref)
            .collect::<Vec<_>>();
        NodeTierPlan::build(
            node,
            current,
            NodeTierInputs::Children {
                children,
                slabs: &local,
            },
            TIER_GRANT,
            binding,
        )
        .unwrap()
    });
    let all = slabs.iter().map(Arc::as_ref).collect::<Vec<_>>();
    let build_root = |slabs, generation, grant| {
        NodeTierPlan::build(
            root,
            generation,
            NodeTierInputs::Children {
                children: children_of(root, &coarser),
                slabs,
            },
            grant,
            binding,
        )
    };
    let plan = build_root(all.as_slice(), current, TIER_GRANT).unwrap();
    assert_eq!(plan.slabs().len(), 16);
    let mut slabs_by_node: BTreeMap<_, _> = slabs
        .iter()
        .map(|slab| (slab.packet().parent(), Arc::clone(slab)))
        .collect();
    let ordered = plan.resolve_slabs(&slabs_by_node).unwrap().unwrap();
    assert!(ordered.iter().map(|slab| slab.receipt()).eq(plan.slabs()));

    let first_node = slabs[0].packet().parent();
    slabs_by_node.remove(&first_node);
    assert!(plan.resolve_slabs(&slabs_by_node).unwrap().is_none());
    slabs_by_node.insert(first_node, Arc::clone(&slabs[1]));
    assert!(plan.resolve_slabs(&slabs_by_node).unwrap().is_none());
    let stale = store
        .reopen_tier_slab(source, first_node, request(3), ROW_GRANT, lod)
        .unwrap()
        .unwrap();
    assert_eq!(stale.receipt(), slabs[0].receipt());
    slabs_by_node.insert(first_node, Arc::new(stale));
    assert!(plan.resolve_slabs(&slabs_by_node).unwrap().is_none());

    assert_eq!(rows_in(&plan), 3);
    assert_eq!(plan.draws().len(), 1);
    assert_eq!(plan.draws()[0].binding.variant_lod, 2);
    assert_eq!(plan.bounds(), Some(plan.draws()[0].bounds));
    assert!(plan.children().contains(&NodeChildMembership::Empty));
    assert!(build_root(&all[1..], current, TIER_GRANT).is_err());
    assert!(build_root(&all, request(3), TIER_GRANT).is_err());
    assert!(
        build_root(
            &all,
            current,
            NodeTierGrant {
                max_rows: 2,
                ..TIER_GRANT
            }
        )
        .is_err()
    );
    assert!(
        build_root(
            &all,
            current,
            NodeTierGrant {
                max_runs: 2,
                ..TIER_GRANT
            }
        )
        .is_err()
    );

    let serialized = serde_json::to_vec(plan.record()).unwrap();
    assert!(
        NodeTierPlan::decode_current(&serialized, &plan, TIER_GRANT)
            .unwrap()
            .is_some()
    );
    assert!(
        NodeTierPlan::decode_current(
            &serialized,
            &plan,
            NodeTierGrant {
                record_bytes: 1,
                ..TIER_GRANT
            }
        )
        .is_err()
    );
    let mut claimed: serde_json::Value = serde_json::from_slice(&serialized).unwrap();
    let layout_byte = &mut claimed["slabs"][0]["layout"]["digest"][0];
    *layout_byte = json!(layout_byte.as_u64().unwrap() ^ 1);
    assert!(
        NodeTierPlan::decode_current(&serde_json::to_vec(&claimed).unwrap(), &plan, TIER_GRANT)
            .unwrap()
            .is_none()
    );
    claimed["version"] = json!(0);
    assert!(matches!(
        NodeTierPlan::decode_current(&serde_json::to_vec(&claimed).unwrap(), &plan, TIER_GRANT),
        Err(WorldError::Version { .. })
    ));

    let plans = || fine.iter().chain(coarser.iter()).chain([&plan]);
    let visits = Cell::new(0);
    let expired = || {
        visits.set(visits.get() + 1);
        visits.get() <= 3
    };
    assert!(
        store
            .publish_tiers_if_current(source, plans(), current, TIER_GRANT, expired)
            .is_err()
    );
    assert!(
        open()
            .reopen_tier(source, &fine[0], TIER_GRANT)
            .unwrap()
            .is_none()
    );
    let published = store
        .publish_tiers_if_current(source, plans(), current, TIER_GRANT, || true)
        .unwrap();
    assert_eq!(published.entries.written_entries, 22);
    let warm = open();
    assert_eq!(
        rows_in(
            &warm
                .reopen_tier(source, &plan, TIER_GRANT)
                .unwrap()
                .unwrap()
        ),
        3
    );
    assert_eq!(
        warm.publish_tiers_if_current(source, plans(), current, TIER_GRANT, || true)
            .unwrap()
            .entries
            .written_entries,
        0
    );

    let mut shipped = std::collections::BTreeMap::new();
    let mut export = |key: &str, bytes: &[u8]| {
        assert!(shipped.insert(key.to_owned(), bytes.to_vec()).is_none());
        Ok(())
    };
    for slab in &slabs {
        warm.export_slab(slab.packet().parent(), &mut export)
            .unwrap();
    }
    for tier in plans() {
        warm.export_tier(tier.node(), &mut export).unwrap();
    }
    let shipped_mount = pack(directory.path(), "shipped-tiers", &shipped);
    let mounted = NodePacketReader::new(
        Vfs::new(vec![shipped_mount.clone()]),
        target.clone(),
        publication_grant,
    )
    .unwrap();
    assert!(mounted.has_tier(root));
    for expected in &slabs {
        let slab = mounted
            .reopen_tier_slab(source, expected.packet().parent(), current, ROW_GRANT, lod)
            .unwrap()
            .unwrap();
        assert_eq!(slab.receipt(), expected.receipt());
    }
    assert!(
        mounted
            .reopen_tier(source, &plan, TIER_GRANT)
            .unwrap()
            .is_some()
    );

    let bindings = PreparedNodeBindings::new(source, lod).unwrap();
    let mut prepared_slabs = std::collections::BTreeMap::new();
    for expected in &slabs {
        let node = expected.packet().parent();
        let receipt = mounted.prepared_slab_receipt(expected).unwrap();
        assert!(mounted.prepared_slab_is_present(node, &receipt).unwrap());
        let prepared = mounted
            .load_prepared_slab(node, &receipt, &bindings, current, ROW_GRANT)
            .unwrap();
        assert_eq!(prepared.receipt(), expected.receipt());
        assert_eq!(prepared.packet().children(), expected.packet().children());
        prepared_slabs.insert(node, Arc::new(prepared));
    }
    let receipt = mounted.prepared_tier_receipt(&plan, TIER_GRANT).unwrap();
    assert!(mounted.prepared_tier_is_present(root, &receipt).unwrap());
    assert!(
        mounted
            .load_prepared_tier(root, &receipt, current, TIER_GRANT, &prepared_slabs)
            .unwrap()
            .same_layout(&plan)
    );
    assert!(
        mounted
            .load_prepared_tier(middle[0], &receipt, current, TIER_GRANT, &prepared_slabs)
            .is_err()
    );
    prepared_slabs.pop_first();
    assert!(
        mounted
            .load_prepared_tier(root, &receipt, current, TIER_GRANT, &prepared_slabs)
            .is_err()
    );

    let damaged = NodePacketReader::new(
        Vfs::new(vec![pack(directory.path(), "damaged-tiers", &shipped)]),
        target.clone(),
        publication_grant,
    )
    .unwrap();
    assert!(damaged.prepared_tier_is_present(root, &receipt).unwrap());
    for entry in fs::read_dir(directory.path().join("damaged-tiers")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "raw") {
            fs::remove_file(path).unwrap();
        }
    }
    assert!(!damaged.prepared_tier_is_present(root, &receipt).unwrap());

    let mut authored = records(&world, scene(rows.clone()));
    authored.insert(MODEL.into(), model(0.25));
    let mounted_assets = Vfs::new(vec![
        pack(directory.path(), "shipped-source", &authored),
        shipped_mount.clone(),
    ]);
    let mounted_pages = PlacementPages::read(&mounted_assets, world.clone(), SPACE).unwrap();
    let mounted_resolver = DonorResolver::new(mounted_pages.source().0, &world);
    let mounted_source = NodePacketSource {
        pages: &mounted_pages,
        resolver: &mounted_resolver,
        recipe,
    };
    let empty_store = HlodProductService::open_node_packets(
        &directory.path().join("empty-derived"),
        target.clone(),
        publication_grant,
    )
    .unwrap();
    assert!(!empty_store.has_tier(root));
    assert!(
        empty_store
            .has_current_canopy_tier(mounted_source, &plan, TIER_GRANT)
            .unwrap()
    );
    authored.insert(MODEL.into(), model(0.4));
    let changed_assets = Vfs::new(vec![
        pack(directory.path(), "changed-shipped-source", &authored),
        shipped_mount,
    ]);
    let changed_pages = PlacementPages::read(&changed_assets, world.clone(), SPACE).unwrap();
    let changed_resolver = DonorResolver::new(changed_pages.source().0, &world);
    assert!(
        !empty_store
            .has_current_canopy_tier(
                NodePacketSource {
                    pages: &changed_pages,
                    resolver: &changed_resolver,
                    recipe,
                },
                &plan,
                TIER_GRANT,
            )
            .unwrap()
    );

    let replaced_mesh = snapshot(directory.path(), "mesh-edit", rows.clone(), &world, 0.4);
    let edited_resolver = DonorResolver::new(replaced_mesh.source().0, &world);
    let edited_source = NodePacketSource {
        pages: &replaced_mesh,
        resolver: &edited_resolver,
        recipe,
    };
    assert!(
        mounted
            .reopen_tier(edited_source, &plan, TIER_GRANT)
            .unwrap()
            .is_none()
    );
    let invalid_donor = warm
        .publish_tiers_if_current(edited_source, [&plan], current, TIER_GRANT, || true)
        .unwrap_err();
    assert!(!invalid_donor.is_publication_conflict());

    let mut moved = rows;
    moved[0].pose.translation[0] = -600.0;
    let changed = snapshot(directory.path(), "changed", moved, &world, 0.25);
    let changed_resolver = DonorResolver::new(changed.source().0, &world);
    let changed_source = NodePacketSource {
        pages: &changed,
        resolver: &changed_resolver,
        recipe,
    };
    assert!(
        mounted
            .reopen_tier(changed_source, &plan, TIER_GRANT)
            .unwrap()
            .is_none()
    );
    let invalid_source = warm
        .publish_tiers_if_current(changed_source, [&plan], current, TIER_GRANT, || true)
        .unwrap_err();
    assert!(!invalid_source.is_publication_conflict());
    assert!(
        open()
            .reopen_tier(source, &plan, TIER_GRANT)
            .unwrap()
            .is_some()
    );

    let affected = slabs
        .iter()
        .find(|slab| {
            slab.packet()
                .members()
                .iter()
                .any(|member| member.id == "west-tree")
        })
        .unwrap();
    let node = affected.packet().parent();
    let original_catalogue = open();
    assert!(
        original_catalogue
            .retained_tier_slab_is_current(source, affected, current,)
            .unwrap()
    );
    let replacement = NodePacket::build(
        &changed,
        &changed_resolver,
        node,
        current,
        recipe,
        lod,
        NodePacketGrant {
            shard_reads: &mut HlodReadBudget::new(16 << 10),
            max_rows: 8,
        },
    )
    .unwrap();
    let competing = original_catalogue
        .publish_if_current(changed_source, &replacement, current, lod, || true)
        .unwrap();
    let superseded = open();
    assert_eq!(
        superseded.catalog_digest(),
        competing.stats.catalog_digest()
    );
    assert_ne!(
        superseded.catalog_digest(),
        original_catalogue.catalog_digest()
    );
    assert!(
        superseded
            .reopen_tier_slab(changed_source, node, current, ROW_GRANT, lod)
            .unwrap()
            .is_some()
    );
    assert!(
        !superseded
            .retained_tier_slab_is_current(source, affected, current)
            .unwrap()
    );

    let unprimed = HlodProductService::open_node_packets(
        &directory.path().join("unprimed-derived"),
        target.clone(),
        publication_grant,
    )
    .unwrap();
    let missing = unprimed
        .publish_tiers_if_current(source, [&plan], current, TIER_GRANT, || true)
        .unwrap_err();
    assert!(!missing.is_publication_conflict());
    let authored = mounted
        .reopen_tier_slab(source, node, current, ROW_GRANT, lod)
        .unwrap()
        .unwrap();
    let authored_plan = NodeTierPlan::build(
        node,
        current,
        NodeTierInputs::Slab(&authored),
        TIER_GRANT,
        binding,
    )
    .unwrap();
    let missing = superseded
        .publish_tiers_if_current(source, [&authored_plan], current, TIER_GRANT, || true)
        .unwrap_err();
    assert!(!missing.is_publication_conflict());

    let conflict = superseded
        .publish_tiers_if_current(source, [&plan], current, TIER_GRANT, || true)
        .unwrap_err();
    assert!(conflict.is_publication_conflict(), "{conflict:?}");
    assert_eq!(open().catalog_digest(), competing.stats.catalog_digest());

    open()
        .publish_if_current(source, affected.packet(), current, lod, || true)
        .unwrap();
    let recovered = open();
    recovered
        .publish_tiers_if_current(source, [&plan], current, TIER_GRANT, || true)
        .unwrap();
    assert!(
        recovered
            .reopen_tier(source, &plan, TIER_GRANT)
            .unwrap()
            .is_some()
    );
}
