use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use mundus_vfs::{Mount, ResourceFingerprint, Vfs};

use super::{forest_bases, request};
use crate::hlod::donors::{DonorRecipe, DonorResolver};
use crate::hlod::node_packet::codec::{NodePacketReadGrant, NodePacketSource};
use crate::hlod::node_packet::{
    NodeChildMembership, NodePacket, NodePacketGrant, NodePacketRecipe,
};
use crate::hlod::service::{HlodProductService, HlodProductTarget, HlodPublicationGrant};
use crate::hlod::{HlodLevel, HlodNode, HlodReadBudget};
use crate::placement_overrides::{self, PlacementOverride};
use crate::{
    BaseAlpha, Bounds, PackedPlacementSource, Placement, PlacementPages, PlacementResolveBudget,
    WORLD_INDEX_KEY, WorldIndex,
};

const MOUNTS: [&str; 3] = [
    "target/cooked-placement-pages/coastal-pack",
    "artifacts/rtgi-120/far-sun-runtime/spawn-pack",
    "artifacts/rtgi-120/sun-horizon-wide/union-pack",
];
const FOREST_BASES: [&str; 12] = [
    "alpine-snag-crown",
    "alpine-snag-trunk",
    "coast-spruce-crown",
    "coast-spruce-trunk",
    "highland-fir-crown",
    "highland-fir-trunk",
    "silver-birch-crown",
    "silver-birch-trunk",
    "valley-oak-crown",
    "valley-oak-trunk",
    "woody-alder-crown",
    "woody-alder-trunk",
];
const MESH_LOD: usize = 2;

#[test]
#[ignore = "requires the pinned Coastal packs via MUNDUS_COASTAL_INPUTS"]
fn cooked_coastal_forest_packet_batch_reconciles_packed_mod_pair() {
    let root = PathBuf::from(std::env::var_os("MUNDUS_COASTAL_INPUTS").expect("MundusEngine root"));
    let temp = tempfile::tempdir_in(root.join("target")).unwrap();
    let space = "coastal-highlands";
    let mounts = MOUNTS.map(|path| Mount::packed(&root.join(path)).unwrap());
    let vfs = Vfs::new(mounts.clone().into());
    let placement_source = PackedPlacementSource::load(&vfs, 8 << 20).unwrap();
    let resolve_grant = PlacementResolveBudget {
        source_bytes: 256 << 20,
        metadata_bytes: 64 << 20,
        staged_bytes: 512 << 20,
        published_bytes: 512 << 20,
        max_placements: 1 << 20,
        max_override_ids: 2,
    };
    let placement_store = temp.path().join("placements");
    let cold = placement_source
        .resolve_if_current(space, &vfs, &placement_store, resolve_grant, || true)
        .unwrap();
    assert!(cold.reads.canonical_scene_bytes > 0);
    let (assets, world) = cold.pages.source();
    let baseline_resolver = DonorResolver::new(assets, world);
    let bases = forest_bases(&FOREST_BASES);
    let recipe = NodePacketRecipe {
        donor: DonorRecipe {
            name: "forest-node-packet",
            version: 1,
            profile: "coastal-mod-proof",
            tier: 2,
        },
        bases: &bases,
    };
    let baseline = NodePacketSource {
        pages: &cold.pages,
        resolver: &baseline_resolver,
        recipe,
    };
    let target = HlodProductTarget {
        world: world.id.clone(),
        space: space.into(),
        profile: "coastal-mod-proof".into(),
        recipe: [3; 32],
    };
    let grant = HlodPublicationGrant {
        metadata_bytes: 64 << 10,
        product_bytes: 256 << 10,
        staged_product_bytes: 1 << 20,
        write_bytes: 2 << 20,
    };
    let read = NodePacketReadGrant {
        product_bytes: 256 << 10,
        max_rows: 4096,
        working_bytes: 2 << 20,
    };
    let output = temp.path().join("nodes");
    let open = || HlodProductService::open_node_packets(&output, target.clone(), grant).unwrap();
    let select = |_: &str| Some(MESH_LOD);
    let build = |source: NodePacketSource<'_>, parent, request| {
        NodePacket::build(
            source.pages,
            source.resolver,
            parent,
            request,
            source.recipe,
            select,
            NodePacketGrant {
                shard_reads: &mut HlodReadBudget::new(512 << 10),
                max_rows: 4096,
            },
        )
    };
    let nodes =
        [[32, 19], [33, 19], [37, 20]].map(|xz| HlodNode::new(HlodLevel::Cell256, xz).unwrap());
    let [west, east, control] = nodes;
    let store = open();
    let mut prime = store.prepare_batch(baseline, request(1), nodes).unwrap();
    prime
        .advance(3, select, || true, |node| build(baseline, node, request(1)))
        .unwrap();
    let initial = prime
        .finish()
        .unwrap()
        .publish_if_current(request(1), || true)
        .unwrap();
    assert_eq!(initial.stats.entries.written_entries, 7);
    let store = open();
    let mut expected = nodes.map(|node| {
        store
            .reopen(baseline, node, request(2), read, select)
            .unwrap()
            .unwrap()
            .members()
            .iter()
            .map(|row| row.id.clone())
            .collect::<BTreeSet<_>>()
    });
    assert_eq!(expected.each_ref().map(BTreeSet::len), [1302, 1702, 310]);

    let ids = ["tree-113725-crown", "tree-113725-trunk"];
    let pair = cold
        .pages
        .pages()
        .iter()
        .filter(|page| page.id.cell == east.xz())
        .flat_map(|page| cold.pages.read_page(page.id).unwrap())
        .filter(|placement| ids.contains(&placement.id.as_str()));
    let overlay = coastal_pair_override(temp.path(), &target, pair, west);
    for id in ids {
        assert!(expected[1].remove(id));
        assert!(expected[0].insert(id.into()));
    }
    let modded_vfs = Vfs::new(mounts.into_iter().chain([overlay]).collect());
    let modded = placement_source
        .resolve_if_current(space, &modded_vfs, &placement_store, resolve_grant, || true)
        .unwrap();
    assert_ne!(modded.authority, cold.authority);
    assert_eq!(modded.reads.canonical_scene_bytes, 0);
    assert!(modded.reads.override_bytes > 0 && modded.reads.effective_page_bytes > 0);
    let (assets, world) = modded.pages.source();
    let mod_resolver = DonorResolver::new(assets, world);
    let effective = NodePacketSource {
        pages: &modded.pages,
        resolver: &mod_resolver,
        recipe,
    };
    for node in [west, east] {
        assert!(
            store
                .reopen(effective, node, request(3), read, select)
                .unwrap()
                .is_none()
        );
    }
    assert!(
        store
            .reopen(effective, control, request(3), read, select)
            .unwrap()
            .is_some()
    );
    let mut batch = store
        .prepare_batch(effective, request(3), [west, east])
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            batch
                .advance(
                    1,
                    select,
                    || true,
                    |node| build(effective, node, request(3))
                )
                .unwrap(),
            1
        );
    }
    let committed = batch
        .finish()
        .unwrap()
        .publish_if_current(request(3), || true)
        .unwrap();
    assert_eq!(committed.stats.entries.written_entries, 5);

    // Under the same winning mods even the effective resolver may reopen with no source payload.
    let warm = placement_source
        .resolve_if_current(
            space,
            &modded_vfs,
            &placement_store,
            PlacementResolveBudget {
                source_bytes: 0,
                ..resolve_grant
            },
            || true,
        )
        .unwrap();
    assert_eq!(warm.authority, modded.authority);
    assert!(warm.publication.is_none());
    let (assets, world) = warm.pages.source();
    let warm_resolver = DonorResolver::new(assets, world);
    let warm = NodePacketSource {
        pages: &warm.pages,
        resolver: &warm_resolver,
        recipe,
    };
    let store = open();
    let mut unchanged = store.prepare_batch(warm, request(4), nodes).unwrap();
    unchanged
        .advance(
            3,
            select,
            || true,
            |node| {
                let packet = store.reopen(warm, node, request(4), read, select)?.unwrap();
                let index = nodes.iter().position(|&parent| parent == node).unwrap();
                let actual = packet
                    .members()
                    .iter()
                    .map(|row| row.id.as_str())
                    .collect::<BTreeSet<_>>();
                assert!(
                    actual
                        .into_iter()
                        .eq(expected[index].iter().map(String::as_str))
                );
                Ok(packet)
            },
        )
        .unwrap();
    let unchanged = unchanged
        .finish()
        .unwrap()
        .publish_if_current(request(4), || true)
        .unwrap();
    assert_eq!(unchanged.entries[2].body, initial.entries[2].body);
    assert_eq!(unchanged.stats.catalog_bytes, 0);
    assert_eq!(unchanged.stats.entries.written_bytes, 0);
    eprintln!(
        "Coastal packed mod: canonical_bootstrap_bytes={}, mod_bytes={}, effective_shard_bytes={}, \
         updated_products={}, written_entries={}, catalog_bytes={}, forest_rows={:?}, warm_catalog_bytes=0",
        cold.reads.canonical_scene_bytes,
        modded.reads.override_bytes,
        modded.reads.effective_page_bytes,
        committed.entries.len(),
        committed.stats.entries.written_entries,
        committed.stats.catalog_bytes,
        expected.each_ref().map(BTreeSet::len),
    );
}

fn coastal_pair_override(
    root: &Path,
    target: &HlodProductTarget,
    pair: impl Iterator<Item = Placement>,
    destination: HlodNode,
) -> Mount {
    let loose = root.join("mod-loose");
    let mut count = 0;
    for mut placement in pair {
        placement.pose.translation[0] -= 4.0;
        let [x, _, z] = placement.pose.translation;
        assert_eq!(
            HlodNode::from_world_xz(HlodLevel::Cell256, [x, z]).unwrap(),
            destination
        );
        let key = placement_overrides::key(&target.world, &target.space, &placement.id).unwrap();
        let id = placement.id.clone();
        let bytes = PlacementOverride::Put { placement }
            .into_bytes(&target.world, &target.space, &id)
            .unwrap();
        let path = loose.join(key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        count += 1;
    }
    assert_eq!(count, 2);
    let output = root.join("mod-pack");
    mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &output).unwrap();
    Mount::packed(&output).unwrap()
}

#[test]
#[ignore = "requires the pinned Coastal packs via MUNDUS_COASTAL_INPUTS"]
fn cooked_coastal_forest_node_packets() {
    let root = PathBuf::from(std::env::var_os("MUNDUS_COASTAL_INPUTS").expect("MundusEngine root"));
    let roots = MOUNTS.map(|path| root.join(path));
    let vfs = Vfs::new(
        roots
            .iter()
            .map(|path| Mount::packed(path).unwrap())
            .collect(),
    );
    let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let pages = PlacementPages::read(&vfs, world.clone(), "coastal-highlands").unwrap();
    let (vfs, world) = pages.source();
    let resolver = DonorResolver::new(vfs, world);
    let bases = forest_bases(&FOREST_BASES);
    let recipe = NodePacketRecipe {
        donor: DonorRecipe {
            name: "forest-node-packet",
            version: 1,
            profile: "coastal-proof",
            tier: 2,
        },
        bases: &bases,
    };
    let select_lod = |_: &str| Some(MESH_LOD);

    // Give the warm snapshot its own catalogs and temporary links to the real
    // immutable shards. Load its placement index, then remove every body link.
    let temporary = tempfile::tempdir_in(root.join("target")).unwrap();
    let warm_pages = coastal_catalogs_without_bodies(temporary.path(), roots, world.clone());
    let (warm_vfs, warm_world) = warm_pages.source();
    let warm_resolver = DonorResolver::new(warm_vfs, warm_world);
    let output = temporary.path().join("derived-packets");
    let target = HlodProductTarget {
        world: world.id.clone(),
        space: pages.space().id.clone(),
        profile: "coastal-proof".into(),
        recipe: [2; 32],
    };
    let publication_grant = HlodPublicationGrant {
        metadata_bytes: 16 << 10,
        product_bytes: 128 << 10,
        staged_product_bytes: 128 << 10,
        write_bytes: 256 << 10,
    };
    let open = || {
        HlodProductService::open_node_packets(&output, target.clone(), publication_grant).unwrap()
    };

    // The shoreline includes empty east leaves. The interior has four populated
    // leaves and spans two storage shards within the same parent.
    for (sequence, cell, shard_count, leaf_rows, oak_rows, packet_bytes) in [
        (1, [37, 20], 1, [202, 108, 0, 0], 74, 17_380),
        (2, [33, 19], 2, [406, 438, 404, 454], 470, 91_362),
    ] {
        let parent = HlodNode::new(HlodLevel::Cell256, cell).unwrap();
        let source_shards = pages
            .pages()
            .iter()
            .filter(|page| page.id.cell == cell)
            .collect::<Vec<_>>();
        assert_eq!(source_shards.len(), shard_count);
        let shard_bytes = source_shards.iter().map(|page| page.byte_len()).sum();
        let row_grant = source_shards
            .iter()
            .map(|page| page.placement_count)
            .sum::<usize>();
        let mut reads = HlodReadBudget::new(shard_bytes);
        let fence = request(sequence);
        let start = Instant::now();
        let packet = NodePacket::build(
            &pages,
            &resolver,
            parent,
            fence,
            recipe,
            select_lod,
            NodePacketGrant {
                shard_reads: &mut reads,
                max_rows: row_grant.try_into().unwrap(),
            },
        )
        .unwrap();
        let build_elapsed = start.elapsed();
        packet.validate().unwrap();
        assert_eq!(packet.parent(), parent);
        assert!(packet.matches_request(fence));
        assert_eq!(reads.used_bytes(), shard_bytes);
        assert!(
            packet
                .shards()
                .iter()
                .map(|shard| shard.page)
                .eq(source_shards.iter().map(|page| page.id))
        );
        for shard in packet.shards() {
            assert_catalog_only(warm_vfs, &pages.page_key(shard.page), shard.body);
        }
        let source = source_shards
            .iter()
            .flat_map(|page| pages.read_page(page.id).unwrap())
            .filter(|row| row.marker.is_none() && FOREST_BASES.contains(&row.base.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            source
                .iter()
                .filter(|row| row.base == "valley-oak-crown")
                .count(),
            oak_rows
        );
        assert_eq!(
            source
                .iter()
                .filter(|row| row.base == "valley-oak-trunk")
                .count(),
            oak_rows
        );
        verify_rows(&pages, &packet, source, leaf_rows, warm_vfs);
        assert!(
            packet
                .dependencies_are_current(&warm_pages, &warm_resolver, recipe, select_lod)
                .unwrap()
        );
        let published = open()
            .publish_if_current(
                NodePacketSource {
                    pages: &pages,
                    resolver: &resolver,
                    recipe,
                },
                &packet,
                fence,
                select_lod,
                || true,
            )
            .unwrap();
        assert_eq!(published.body.len, packet_bytes);
        assert_eq!(published.stats.entries.written_entries, 3);
        let reissued = request(sequence + 100);
        let reopened = open()
            .reopen(
                NodePacketSource {
                    pages: &warm_pages,
                    resolver: &warm_resolver,
                    recipe,
                },
                parent,
                reissued,
                NodePacketReadGrant {
                    product_bytes: packet_bytes,
                    max_rows: row_grant as u32,
                    working_bytes: 1 << 20,
                },
                select_lod,
            )
            .unwrap()
            .unwrap();
        assert_eq!(reopened.members(), packet.members());
        assert_eq!(reopened.children(), packet.children());
        assert_eq!(reopened.buckets(), packet.buckets());
        assert_eq!(reopened.poses(), packet.poses());
        assert!(reopened.matches_request(reissued));

        let pose_bytes = std::mem::size_of_val(packet.poses());
        let member_bytes = std::mem::size_of_val(packet.members())
            + packet
                .members()
                .iter()
                .map(|row| row.id.len())
                .sum::<usize>();
        eprintln!(
            "Coastal parent {cell:?}: shards={shard_count}, placement_payload_bytes={shard_bytes}, \
             source_rows={row_grant}, forest_rows={}, buckets={}, leaves={leaf_rows:?}, \
             build_elapsed={build_elapsed:?}, derived_packet_bytes={packet_bytes}, estimated_pose_bytes={pose_bytes}, \
             estimated_member_bytes={member_bytes}, warm_payload_bytes=0",
            packet.poses().len(),
            packet.buckets().len(),
        );
    }
}

fn coastal_catalogs_without_bodies(
    temporary: &Path,
    roots: [PathBuf; 3],
    world: Arc<WorldIndex>,
) -> PlacementPages {
    let mut links = Vec::new();
    let mounts: Vec<_> = roots
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let scratch_mount = temporary.join(index.to_string());
            fs::create_dir(&scratch_mount).unwrap();
            fs::copy(source.join("active.idx"), scratch_mount.join("active.idx")).unwrap();
            fs::File::create(scratch_mount.join("catalog.lock")).unwrap();
            for entry in fs::read_dir(source).unwrap() {
                let body = entry.unwrap().path();
                if body.extension().is_some_and(|extension| extension == "raw") {
                    let link = scratch_mount.join(body.file_name().unwrap());
                    fs::hard_link(body, &link).unwrap();
                    links.push(link);
                }
            }
            Mount::packed(&scratch_mount).unwrap()
        })
        .collect();
    let pages = PlacementPages::read(&Vfs::new(mounts), world, "coastal-highlands").unwrap();
    for link in links {
        fs::remove_file(link).unwrap();
    }
    pages
}

fn assert_catalog_only(vfs: &Vfs, key: &str, expected: ResourceFingerprint) {
    let read = vfs.resource_fingerprint(key, 0).unwrap();
    assert_eq!(read.fingerprint, expected, "{key}");
    assert_eq!(read.payload_bytes_read, 0, "{key}");
    assert_eq!(
        vfs.read(key).unwrap_err().kind(),
        ErrorKind::InvalidData,
        "{key}"
    );
}

fn verify_rows(
    pages: &PlacementPages,
    packet: &NodePacket,
    source: Vec<Placement>,
    leaf_rows: [u32; 4],
    warm_vfs: &Vfs,
) {
    let [x, z] = packet.parent().xz().map(|coordinate| coordinate * 2);
    let expected_nodes = [[x, z], [x, z + 1], [x + 1, z], [x + 1, z + 1]];
    let mut expected = BTreeMap::new();
    let mut expected_bounds = [None; 4];
    for row in source {
        let leaf = [row.pose.translation[0], row.pose.translation[2]]
            .map(|coordinate| (f64::from(coordinate) / 128.0).floor() as i128);
        let quadrant = expected_nodes
            .iter()
            .position(|&node| node == leaf)
            .unwrap();
        let bounds = pages.placement_bounds(&row).unwrap();
        expected_bounds[quadrant] = enclose(expected_bounds[quadrant], Some(bounds));
        assert!(
            expected
                .insert(row.id.clone(), (row, quadrant, bounds))
                .is_none()
        );
    }
    assert_eq!(packet.members().len(), expected.len());
    assert_eq!(packet.poses().len(), expected.len());
    let (_, world) = pages.source();
    let mut next_row = 0;
    let mut material_rows = [0; 2];
    let mut actual_bounds = [None; 4];
    let mut parent_bounds = None;
    for (bucket_id, bucket) in packet.buckets().iter().enumerate() {
        assert_eq!(bucket.mesh_lod, MESH_LOD);
        assert!(bucket.mesh.lods[MESH_LOD].indices > 0 && bucket.mesh.skin.is_none());
        assert_catalog_only(warm_vfs, &bucket.mesh.key, bucket.mesh_body);
        let (texture, body) = bucket.texture.as_ref().expect("real Coastal tree texture");
        assert_catalog_only(warm_vfs, &texture.key, *body);
        let authored = world
            .base_objects
            .iter()
            .find(|entry| entry.id == bucket.mesh.id)
            .unwrap();
        assert_eq!(bucket.color, authored.color);
        assert_eq!(bucket.alpha, authored.alpha);
        assert_eq!(
            Some(texture.id.as_str()),
            authored.base_color_texture.as_deref()
        );
        let class = if authored.id.ends_with("-crown") {
            assert_eq!(bucket.alpha, BaseAlpha::Mask { cutoff: 0.45 });
            0
        } else {
            assert!(authored.id.ends_with("-trunk"));
            assert!(bucket.alpha.is_opaque());
            1
        };
        material_rows[class] += bucket.parent.rows.end - bucket.parent.rows.start;
        assert_eq!(bucket.parent.rows.start, next_row);
        let mut bucket_bounds = None;
        for (quadrant, child) in bucket.children.iter().enumerate() {
            assert_eq!(child.rows.start, next_row);
            let mut bounds = None;
            for index in child.rows.clone().map(|row| row as usize) {
                let member = &packet.members()[index];
                let base = &packet.bases()[member.base as usize];
                let (source, source_quadrant, source_bounds) = expected.remove(&member.id).unwrap();
                assert_eq!(base.bucket as usize, bucket_id);
                assert_eq!(base.id, source.base);
                assert_eq!(source_quadrant, quadrant);
                assert_eq!(packet.poses()[index], source.pose);
                assert_eq!(base.id, authored.id);
                bounds = enclose(bounds, Some(source_bounds));
            }
            assert_eq!(child.bounds, bounds);
            actual_bounds[quadrant] = enclose(actual_bounds[quadrant], child.bounds);
            bucket_bounds = enclose(bucket_bounds, child.bounds);
            next_row = child.rows.end;
        }
        assert_eq!(bucket.parent.rows.end, next_row);
        assert_eq!(bucket.parent.bounds, bucket_bounds);
        parent_bounds = enclose(parent_bounds, bucket.parent.bounds);
    }
    assert!(expected.is_empty());
    assert_eq!(next_row as usize, packet.poses().len());
    assert!(material_rows[0] > 0 && material_rows[0] == material_rows[1]);
    assert_eq!(actual_bounds, expected_bounds);
    assert_eq!(
        parent_bounds,
        expected_bounds.into_iter().fold(None, enclose)
    );
    for (quadrant, receipt) in packet.children().iter().enumerate() {
        assert_eq!(receipt.node.level(), HlodLevel::Cell128);
        assert_eq!(receipt.node.xz(), expected_nodes[quadrant]);
        assert_eq!(receipt.node.parent(), Some(packet.parent()));
        let rows = match receipt.membership {
            NodeChildMembership::Empty => 0,
            NodeChildMembership::Members { rows, fingerprint } => {
                assert_ne!(fingerprint, [0; 32]);
                rows.get()
            }
        };
        assert_eq!(rows, leaf_rows[quadrant]);
    }
}

fn enclose(left: Option<Bounds>, right: Option<Bounds>) -> Option<Bounds> {
    match (left, right) {
        (Some(left), Some(right)) => Some(Bounds {
            min: std::array::from_fn(|axis| left.min[axis].min(right.min[axis])),
            max: std::array::from_fn(|axis| left.max[axis].max(right.max[axis])),
        }),
        (left, right) => left.or(right),
    }
}
