use std::fs;
use std::path::Path;
use std::sync::Arc;

use mundus_vfs::{Mount, publish};
use serde_json::{Value, json};

use crate::placement_pages::write_pages;
use crate::{
    BaseAlpha, BaseGeometry, BaseObject, MeshAsset, MeshLod, Pose, Primitive, Space, SpawnPoint,
    WORLD_FORMAT_VERSION, WorldRepresentation,
};

use super::donors::geometry::GroupPlacementBases;
use super::placement_contributions::{LeafPlacementContribution, PlacementShardContributions};
use super::*;

mod forest_canopy_catalogue;
mod node_packet_coastal;
mod node_packet_tiers;

const MODEL: &str = "assets/tree.mesh";
const SPACE: &str = "coast";

fn world() -> Arc<NativeWorld> {
    Arc::new(NativeWorld::test_with_bases(
        crate::WorldIndex {
            version: crate::WORLD_INDEX_FORMAT_VERSION,
            record_bases: Vec::new(),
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
            meshes: vec![MeshAsset {
                tangents: false,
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
        },
        vec![
            BaseObject {
                id: "tree".into(),
                geometry: BaseGeometry::Mesh {
                    mesh: "tree".into(),
                },
                color: [1.0; 3],
                alpha: BaseAlpha::default(),
                normal_texture: None,
                metallic_roughness_texture: None,
                base_color_texture: None,
                lod_materials: Default::default(),
                origin: None,
            },
            BaseObject {
                id: "rock".into(),
                geometry: BaseGeometry::Primitive {
                    primitive: Primitive::Box { size: [1.0; 3] },
                },
                color: [1.0; 3],
                alpha: BaseAlpha::default(),
                normal_texture: None,
                metallic_roughness_texture: None,
                base_color_texture: None,
                lod_materials: Default::default(),
                origin: None,
            },
        ],
    ))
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

fn records(world: &NativeWorld, scene: SpaceScene) -> BTreeMap<String, Vec<u8>> {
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

fn forest_pages(
    root: &Path,
    name: &str,
    world: &Arc<NativeWorld>,
    rows: Vec<Placement>,
) -> PlacementPages {
    let bodies = records(world, scene(rows));
    let source = Vfs::new(vec![pack(root, name, &bodies)]);
    PlacementPages::read(&source, world.clone(), SPACE).unwrap()
}

fn forest_bases(ids: &[&str]) -> GroupPlacementBases {
    GroupPlacementBases::try_from(ids.iter().map(|&id| id.to_owned()).collect::<BTreeSet<_>>())
        .unwrap()
}

fn forest_placement(id: &str, base: &str, [x, z]: [f32; 2]) -> Placement {
    let mut row = placement(id, base, x);
    row.pose.translation[2] = z;
    row
}

#[test]
fn forest_shard_partitions_four_signed_quadrants_and_preserves_paired_rows() {
    let directory = tempfile::tempdir().unwrap();
    let mut world = world();
    let trunk = BaseObject {
        id: "trunk".into(),
        ..world.bases()[0].clone()
    };
    Arc::make_mut(&mut world).test_edit(|_, bases| bases.push(trunk));
    let edge = -128_f32;
    let before = edge.next_down();
    let mut crown = forest_placement("a-crown", "tree", [before, before]);
    crown.origin = Some("authored-tree".into());
    crown.pose.rotation = glam::Quat::from_rotation_y(0.4).to_array();
    let trunk = Placement {
        id: "b-trunk".into(),
        base: "trunk".into(),
        ..crown.clone()
    };
    let mut inspectable = forest_placement("inspectable-tree", "tree", [before, before]);
    inspectable.marker = Some(PlacementMarker::Inspectable);
    let rows = vec![
        forest_placement("at-both-edges", "tree", [edge, edge]),
        forest_placement("at-x-edge", "tree", [edge, before]),
        forest_placement("at-z-edge", "tree", [before, edge]),
        forest_placement("unselected-rock", "rock", [before, before]),
        inspectable,
        trunk.clone(),
        crown.clone(),
    ];
    let pages = forest_pages(directory.path(), "four-leaves", &world, rows);
    let page = &pages.pages()[0];
    let bases = forest_bases(&["tree", "trunk"]);
    let mut short = HlodReadBudget::new(page.byte_len() - 1);
    assert!(matches!(
        PlacementShardContributions::read(&pages, page.id, &bases, &mut short),
        Err(WorldError::ReadGrant { .. })
    ));
    assert_eq!(short.used_bytes(), 0);

    let mut budget = HlodReadBudget::new(page.byte_len());
    let partition =
        PlacementShardContributions::read(&pages, page.id, &bases, &mut budget).unwrap();
    assert_eq!(budget.used_bytes(), page.byte_len());
    assert_eq!(partition.provenance().page.cell, [-1, -1]);
    assert_eq!(
        partition.provenance().body,
        pages.page_fingerprint(page.id, 0).unwrap().fingerprint
    );
    let leaves = partition.leaves();
    assert_eq!(
        leaves
            .iter()
            .map(|leaf| leaf.leaf().xz())
            .collect::<Vec<_>>(),
        [[-2, -2], [-2, -1], [-1, -2], [-1, -1]]
    );
    assert!(
        leaves
            .iter()
            .all(|leaf| leaf.leaf().level() == HlodLevel::Cell128)
    );
    assert_eq!(leaves[0].placements(), [crown, trunk]);
    assert_eq!(leaves[1].placements()[0].id, "at-z-edge");
    assert_eq!(leaves[2].placements()[0].id, "at-x-edge");
    assert_eq!(leaves[3].placements()[0].id, "at-both-edges");
    assert!(
        pages
            .placement_bounds(&leaves[0].placements()[0])
            .unwrap()
            .max[0]
            > edge
    );
}

#[test]
fn forest_leaf_key_survives_resharding_and_removes_the_old_member_after_a_move() {
    let directory = tempfile::tempdir().unwrap();
    let world = world();
    let mut rows: Vec<_> = (0..1023)
        .map(|n| forest_placement(&format!("a-rock-{n:04}"), "rock", [10.0, 10.0]))
        .collect();
    rows.push(forest_placement("forest-a", "tree", [128.0, 128.0]));
    rows.push(forest_placement("forest-b", "tree", [190.0, 150.0]));
    let original = forest_pages(directory.path(), "original", &world, rows.clone());
    rows.push(forest_placement("a-rock-added", "rock", [10.0, 10.0]));
    rows.iter_mut()
        .find(|row| row.id == "forest-a")
        .unwrap()
        .origin = Some("changed-provenance".into());
    let resharded = forest_pages(directory.path(), "resharded", &world, rows.clone());
    let bases = forest_bases(&["tree"]);
    let read = |pages: &PlacementPages| {
        pages
            .pages()
            .iter()
            .map(|page| {
                PlacementShardContributions::read(
                    pages,
                    page.id,
                    &bases,
                    &mut HlodReadBudget::new(page.byte_len()),
                )
                .unwrap()
            })
            .collect::<Vec<_>>()
    };
    let original = read(&original);
    let after = read(&resharded);
    assert_eq!(original.len(), 2);
    assert_eq!(after.len(), 2);
    assert_eq!(original[0].leaves()[0].placements()[0].id, "forest-a");
    assert!(after[0].leaves().is_empty());
    assert_eq!(after[1].leaves()[0].placements().len(), 2);
    for (before, after) in original.iter().zip(&after) {
        assert_ne!(before.provenance(), after.provenance());
    }
    let stable = resharded
        .page_fingerprint(after[0].provenance().page, 0)
        .unwrap();
    assert_eq!(stable.fingerprint, after[0].provenance().body);
    assert_eq!(stable.payload_bytes_read, 0);
    let merge = |shards: Vec<PlacementShardContributions>| {
        LeafPlacementContribution::merge(
            shards
                .into_iter()
                .rev()
                .flat_map(PlacementShardContributions::into_leaves),
        )
        .unwrap()
        .unwrap()
    };
    let before = merge(original);
    let after = merge(after);
    assert!(before.placements()[0].origin.is_none());
    assert_eq!(
        after.placements()[0].origin.as_deref(),
        Some("changed-provenance")
    );
    assert_eq!(
        before.membership_fingerprint(),
        after.membership_fingerprint()
    );

    let moved_row = rows.iter_mut().find(|row| row.id == "forest-a").unwrap();
    moved_row.pose.rotation = glam::Quat::from_rotation_y(0.4).to_array();
    let rotated = forest_pages(directory.path(), "rotated", &world, rows.clone());
    let rotated = merge(read(&rotated));
    assert_eq!(rotated.leaf(), after.leaf());
    assert_ne!(
        rotated.membership_fingerprint(),
        after.membership_fingerprint()
    );

    rows.iter_mut()
        .find(|row| row.id == "forest-a")
        .unwrap()
        .pose
        .translation[0] = 128_f32.next_down();
    let moved = forest_pages(directory.path(), "moved", &world, rows);
    let mut moved_leaves = read(&moved)
        .into_iter()
        .flat_map(PlacementShardContributions::into_leaves);
    let new_leaf = moved_leaves.next().unwrap();
    let old_leaf = moved_leaves.next().unwrap();
    assert!(moved_leaves.next().is_none());
    assert_eq!(new_leaf.leaf().xz(), [0, 1]);
    assert_eq!(new_leaf.placements()[0].id, "forest-a");
    assert_eq!(old_leaf.leaf(), after.leaf());
    assert_eq!(old_leaf.placements()[0].id, "forest-b");
    assert_ne!(
        old_leaf.membership_fingerprint(),
        after.membership_fingerprint()
    );
    assert!(LeafPlacementContribution::merge([new_leaf, old_leaf]).is_err());
}

#[test]
fn forest_partition_rejects_duplicate_rows_and_duplicate_leaf_contributions() {
    let directory = tempfile::tempdir().unwrap();
    let world = world();
    let tree = forest_placement("duplicate", "tree", [10.0, 10.0]);
    let duplicate = forest_pages(
        directory.path(),
        "duplicate",
        &world,
        vec![tree.clone(), tree.clone()],
    );
    let valid = forest_pages(directory.path(), "one-tree", &world, vec![tree]);
    let bases = forest_bases(&["tree"]);
    let read = |pages: &PlacementPages| {
        PlacementShardContributions::read(
            pages,
            pages.pages()[0].id,
            &bases,
            &mut HlodReadBudget::new(pages.pages()[0].byte_len()),
        )
    };
    assert!(read(&duplicate).is_err());
    assert!(
        LeafPlacementContribution::merge(
            read(&valid)
                .unwrap()
                .into_leaves()
                .into_iter()
                .chain(read(&valid).unwrap().into_leaves())
        )
        .is_err()
    );
}

#[test]
fn forest_partition_rejects_an_out_of_shard_pose_even_with_current_body_fingerprint() {
    let directory = tempfile::tempdir().unwrap();
    let world = world();
    let mut bodies = records(
        &world,
        scene(vec![forest_placement("tree", "tree", [10.0, 10.0])]),
    );
    let index_key = PlacementPages::index_key(&world.id, SPACE);
    let wire = Vfs::new(vec![pack(directory.path(), "valid", &bodies)]);
    let original = PlacementPages::read(&wire, world.clone(), SPACE).unwrap();
    let id = original.pages()[0].id;
    let page_key = original.page_key(id);
    let mut body: Value = serde_json::from_slice(&bodies[&page_key]).unwrap();
    body["placements"][0]["pose"]["translation"][0] = json!(300.0);
    let body = serde_json::to_vec(&body).unwrap();
    let mut index: Value = serde_json::from_slice(&bodies[&index_key]).unwrap();
    index["pages"][0]["payload"]["byte_len"] = json!(body.len());
    index["pages"][0]["payload"]["digest"] = json!(blake3::hash(&body).to_hex().as_str());
    bodies.insert(page_key, body);
    bodies.insert(index_key, serde_json::to_vec(&index).unwrap());
    let vfs = Vfs::new(vec![pack(directory.path(), "foreign-owner", &bodies)]);
    let pages = PlacementPages::read(&vfs, world, SPACE).unwrap();
    let body = pages.page_fingerprint(id, 0).unwrap();
    let mut budget = HlodReadBudget::new(body.fingerprint.len);
    assert!(
        PlacementShardContributions::read(&pages, id, &forest_bases(&["tree"]), &mut budget)
            .is_err()
    );
    assert_eq!(budget.used_bytes(), body.fingerprint.len);
}

#[test]
fn forest_node_packet_shares_parent_rows_and_authenticates_empty_children() {
    use super::donors::{DonorRecipe, DonorResolver};
    use super::node_packet::codec::{self, NodePacketProof, NodePacketReadGrant, NodePacketSource};
    use super::node_packet::{NodeChildMembership, NodePacket, NodePacketGrant, NodePacketRecipe};
    use crate::TextureAsset;

    let directory = tempfile::tempdir().unwrap();
    let mut world = world();
    Arc::make_mut(&mut world).test_edit(|header, bases| {
        header.textures.push(TextureAsset {
            format: crate::TextureFormat::BaseColorSrgb,
            id: "canopy".into(),
            key: "canopy.rgba8".into(),
            width: 1,
            height: 1,
        });
        let crown = BaseObject {
            id: "crown".into(),
            alpha: BaseAlpha::Mask { cutoff: 0.6 },
            normal_texture: None,
            metallic_roughness_texture: None,
            base_color_texture: Some("canopy".into()),
            ..bases[0].clone()
        };
        bases.push(crown.clone());
        bases.push(BaseObject {
            id: "crown-variant".into(),
            ..crown
        });
    });
    let rows = vec![
        forest_placement("a-trunk", "tree", [127.875, 10.0]),
        forest_placement("z-crown", "crown", [10.0, 10.0]),
        forest_placement("a-crown", "crown-variant", [20.0, 120.0]),
        forest_placement("second-child-crown", "crown-variant", [20.0, 128.0]),
        forest_placement("far-trunk", "tree", [128.0, 128.0]),
        forest_placement("outside-parent", "tree", [272.0, 20.0]),
    ];
    let snapshot = |name, rows, alpha| {
        let mut bodies = records(&world, scene(rows));
        bodies.insert(MODEL.into(), model(0.25));
        bodies.insert("canopy.rgba8".into(), vec![20, 40, 60, alpha]);
        let source = Vfs::new(vec![pack(directory.path(), name, &bodies)]);
        PlacementPages::read(&source, world.clone(), SPACE).unwrap()
    };
    let pages = snapshot("node-rows", rows.clone(), 128);
    let (vfs, world) = pages.source();
    let resolver = DonorResolver::new(vfs, world);
    let bases = forest_bases(&["crown", "crown-variant", "tree"]);
    let recipe = NodePacketRecipe {
        donor: DonorRecipe {
            name: "node-packet",
            version: 1,
            profile: "test",
            tier: 0,
        },
        bases: &bases,
    };
    let parent = HlodNode::new(HlodLevel::Cell256, [0, 0]).unwrap();
    let mut budget = HlodReadBudget::new(pages.pages()[0].byte_len());
    let packet = NodePacket::build(
        &pages,
        &resolver,
        parent,
        request(1),
        recipe,
        |_| Some(0),
        NodePacketGrant {
            shard_reads: &mut budget,
            max_rows: 5,
        },
    )
    .unwrap();
    assert_eq!(budget.used_bytes(), pages.pages()[0].byte_len());
    assert_eq!(packet.parent(), parent);
    assert!(packet.matches_request(request(1)));
    assert!(!packet.matches_request(request(2)));
    assert_eq!(packet.shards().len(), 1);
    assert_eq!(packet.buckets().len(), 2);
    assert_eq!(packet.poses().len(), 5);
    assert_eq!(packet.members().len(), 5);
    assert_eq!(packet.bases().len(), 3);
    assert_eq!(packet.bases()[0].bucket, packet.bases()[1].bucket);
    assert_eq!(packet.children()[2].node.xz(), [1, 0]);
    assert_eq!(packet.children()[2].membership, NodeChildMembership::Empty);
    let crown = &packet.buckets()[packet.bases()[0].bucket as usize];
    assert_eq!(crown.alpha, BaseAlpha::Mask { cutoff: 0.6 });
    assert_eq!(crown.texture.as_ref().unwrap().0.id, "canopy");
    assert_eq!(crown.parent.rows.end - crown.parent.rows.start, 3);
    let first = crown.children[0].rows.start as usize;
    assert_eq!(packet.members()[first].id, "a-crown");
    assert_eq!(packet.members()[first + 1].id, "z-crown");
    assert_eq!(packet.poses()[first].translation[2], 120.0);
    assert_eq!(crown.children[0].rows.end, crown.children[1].rows.start);
    let opaque = &packet.buckets()[packet.bases()[2].bucket as usize];
    assert!(opaque.children[0].bounds.unwrap().max[0] > 128.0);
    assert!(opaque.parent.bounds.unwrap().max[0] >= opaque.children[0].bounds.unwrap().max[0]);
    assert!(packet.validate().is_ok());

    let source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe,
    };
    let grant = NodePacketReadGrant {
        product_bytes: 8 << 10,
        max_rows: 8,
        working_bytes: 16 << 10,
    };
    let mut bytes = Vec::new();
    assert!(codec::write(&packet, &mut bytes, 55).is_err());
    assert!(bytes.is_empty());
    codec::write(&packet, &mut bytes, grant.product_bytes).unwrap();
    let proof = |body: &[u8]| NodePacketProof {
        parent,
        shards: packet.shards(),
        selection: codec::selection_identity(source, parent).unwrap(),
        identity: codec::identity(&packet),
        body: ResourceFingerprint {
            len: body.len() as u64,
            digest: *blake3::hash(body).as_bytes(),
        },
    };
    let reopen = |bytes: &[u8], proof, grant| {
        codec::reopen(source, proof, bytes, grant, request(2), |_| Some(0))
    };
    let reopened = reopen(&bytes, proof(&bytes), grant).unwrap().unwrap();
    assert_eq!(reopened.children(), packet.children());
    assert_eq!(reopened.buckets(), packet.buckets());
    assert_eq!(reopened.poses(), packet.poses());
    assert_eq!(reopened.members(), packet.members());
    assert!(reopened.matches_request(request(2)));
    assert!(
        reopen(
            &bytes,
            proof(&bytes),
            NodePacketReadGrant {
                max_rows: 4,
                ..grant
            }
        )
        .is_err()
    );
    assert!(
        reopen(
            &bytes,
            proof(&bytes),
            NodePacketReadGrant {
                working_bytes: 1,
                ..grant
            }
        )
        .is_err()
    );
    let mut wrong_version = bytes.clone();
    wrong_version[8..12].copy_from_slice(&0u32.to_le_bytes());
    assert!(reopen(&wrong_version, proof(&bytes), grant).is_err());
    assert!(matches!(
        reopen(&wrong_version, proof(&wrong_version), grant),
        Err(WorldError::Version { found: 0, .. })
    ));
    let mut invalid_spans = bytes;
    let first_span = 56
        + packet
            .bases()
            .iter()
            .map(|base| 8 + base.id.len())
            .sum::<usize>();
    invalid_spans[first_span..first_span + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(reopen(&invalid_spans, proof(&invalid_spans), grant).is_err());

    let mut outside = rows.clone();
    outside.last_mut().unwrap().pose.translation[0] = 273.0;
    let current = |pages: &PlacementPages| {
        let (vfs, world) = pages.source();
        packet
            .dependencies_are_current(pages, &DonorResolver::new(vfs, world), recipe, |_| Some(0))
            .unwrap()
    };
    assert!(current(&snapshot("outside-change", outside, 128)));
    assert!(!current(&snapshot("material-change", rows.clone(), 99)));
    let mut moved = rows;
    moved[0].pose.translation[0] = 128.0;
    assert!(!current(&snapshot("local-move", moved, 128)));
    assert!(
        NodePacket::build(
            &pages,
            &resolver,
            parent,
            request(1),
            recipe,
            |_| Some(0),
            NodePacketGrant {
                shard_reads: &mut HlodReadBudget::new(1 << 20),
                max_rows: 4
            }
        )
        .is_err()
    );
    let empty = HlodNode::new(HlodLevel::Cell256, [-1, 0]).unwrap();
    let empty = NodePacket::build(
        &pages,
        &resolver,
        empty,
        request(1),
        recipe,
        |_| panic!("empty node has no donors"),
        NodePacketGrant {
            shard_reads: &mut HlodReadBudget::new(0),
            max_rows: 0,
        },
    )
    .unwrap();
    assert!(empty.shards().is_empty() && empty.poses().is_empty());
    assert!(
        empty
            .children()
            .iter()
            .all(|child| child.membership == NodeChildMembership::Empty)
    );
}

#[test]
fn forest_node_packet_rejects_duplicate_ids_across_shards_and_quadrants() {
    use super::donors::{DonorRecipe, DonorResolver};
    use super::node_packet::{NodePacket, NodePacketGrant, NodePacketRecipe};

    let directory = tempfile::tempdir().unwrap();
    let world = world();
    let mut rows: Vec<_> = (0..1023)
        .map(|index| forest_placement(&format!("rock-{index:04}"), "rock", [10.0, 10.0]))
        .collect();
    rows.push(forest_placement("same-tree", "tree", [10.0, 10.0]));
    rows.push(forest_placement("same-tree", "tree", [10.0, 130.0]));
    let mut bodies = records(&world, scene(rows));
    bodies.insert(MODEL.into(), model(0.25));
    let source = Vfs::new(vec![pack(directory.path(), "duplicates", &bodies)]);
    let pages = PlacementPages::read(&source, world, SPACE).unwrap();
    let (vfs, world) = pages.source();
    let resolver = DonorResolver::new(vfs, world);
    let bases = forest_bases(&["tree"]);
    let result = NodePacket::build(
        &pages,
        &resolver,
        HlodNode::new(HlodLevel::Cell256, [0, 0]).unwrap(),
        request(1),
        NodePacketRecipe {
            donor: DonorRecipe {
                name: "node-packet",
                version: 1,
                profile: "test",
                tier: 0,
            },
            bases: &bases,
        },
        |_| Some(0),
        NodePacketGrant {
            shard_reads: &mut HlodReadBudget::new(1 << 20),
            max_rows: 2,
        },
    );
    assert!(
        matches!(result, Err(WorldError::Invalid(message)) if message.contains("duplicate or foreign placement same-tree"))
    );
}

#[test]
fn forest_node_packet_store_publishes_local_receipts_and_preserves_unchanged_rows() {
    use super::donors::{DonorRecipe, DonorResolver};
    use super::node_packet::codec::{NodePacketReadGrant, NodePacketSource};
    use super::node_packet::{NodePacket, NodePacketGrant, NodePacketRecipe};
    use super::service::node_packet::NodePacketStore;
    use super::service::{HlodProductService, HlodProductTarget, HlodPublicationGrant};

    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("node-packets");
    let world = world();
    let target = HlodProductTarget {
        world: world.id.clone(),
        space: SPACE.into(),
        profile: "node-packets".into(),
        recipe: [1; 32],
    };
    let grant = HlodPublicationGrant {
        metadata_bytes: 16 << 10,
        product_bytes: 16 << 10,
        staged_product_bytes: 16 << 10,
        write_bytes: 64 << 10,
    };
    let open = || HlodProductService::open_node_packets(&output, target.clone(), grant).unwrap();
    let rows = vec![
        forest_placement("west-tree", "tree", [20.0, 20.0]),
        forest_placement("east-tree", "tree", [340.0, 20.0]),
        forest_placement("unselected-rock", "rock", [30.0, 20.0]),
    ];
    let snapshot = |name, rows, model_height| {
        let mut bodies = records(&world, scene(rows));
        bodies.insert(MODEL.into(), model(model_height));
        let vfs = Vfs::new(vec![pack(directory.path(), name, &bodies)]);
        PlacementPages::read(&vfs, world.clone(), SPACE).unwrap()
    };
    let bases = forest_bases(&["tree"]);
    let recipe = NodePacketRecipe {
        donor: DonorRecipe {
            name: "node-packets",
            version: 1,
            profile: "test",
            tier: 0,
        },
        bases: &bases,
    };
    let select_lod = |_: &str| Some(0);
    let build = |pages: &PlacementPages, parent, fence| {
        let (vfs, world) = pages.source();
        NodePacket::build(
            pages,
            &DonorResolver::new(vfs, world),
            parent,
            fence,
            recipe,
            select_lod,
            NodePacketGrant {
                shard_reads: &mut HlodReadBudget::new(16 << 10),
                max_rows: 8,
            },
        )
        .unwrap()
    };
    let publish = |store: &NodePacketStore, pages: &PlacementPages, packet: &NodePacket, fence| {
        let (vfs, world) = pages.source();
        store.publish_if_current(
            NodePacketSource {
                pages,
                resolver: &DonorResolver::new(vfs, world),
                recipe,
            },
            packet,
            fence,
            select_lod,
            || true,
        )
    };
    let reopen = |store: &NodePacketStore, pages: &PlacementPages, parent, fence| {
        let (vfs, world) = pages.source();
        store
            .reopen(
                NodePacketSource {
                    pages,
                    resolver: &DonorResolver::new(vfs, world),
                    recipe,
                },
                parent,
                fence,
                NodePacketReadGrant {
                    product_bytes: 16 << 10,
                    max_rows: 8,
                    working_bytes: 32 << 10,
                },
                select_lod,
            )
            .unwrap()
    };
    let west = HlodNode::new(HlodLevel::Cell256, [0, 0]).unwrap();
    let east = HlodNode::new(HlodLevel::Cell256, [1, 0]).unwrap();
    let baseline = snapshot("baseline", rows.clone(), 0.25);
    let empty = open();
    assert!(reopen(&empty, &baseline, west, request(1)).is_none());
    let west_packet = build(&baseline, west, request(1));
    let west_body = publish(&empty, &baseline, &west_packet, request(1)).unwrap();
    assert!(!west_body.reused_body);
    assert_eq!(west_body.stats.entries.written_entries, 3);
    assert!(publish(&empty, &baseline, &west_packet, request(1)).is_err());
    let east_packet = build(&baseline, east, request(2));
    assert!(publish(&empty, &baseline, &east_packet, request(2)).is_err());
    publish(&open(), &baseline, &east_packet, request(2)).unwrap();
    let warm = open();
    let west_reopened = reopen(&warm, &baseline, west, request(3)).unwrap();
    assert!(west_reopened.matches_request(request(3)));
    assert_eq!(west_reopened.members(), west_packet.members());
    assert_eq!(west_reopened.children(), west_packet.children());

    // A wider authored roster changes only parents containing the new candidate.
    let wider_bases = forest_bases(&["tree", "rock"]);
    let (vfs, world) = baseline.source();
    let wider_resolver = DonorResolver::new(vfs, world);
    let wider = NodePacketSource {
        pages: &baseline,
        resolver: &wider_resolver,
        recipe: NodePacketRecipe {
            bases: &wider_bases,
            ..recipe
        },
    };
    let reopen_wider = |parent| {
        warm.reopen(
            wider,
            parent,
            request(4),
            NodePacketReadGrant {
                product_bytes: 16 << 10,
                max_rows: 8,
                working_bytes: 32 << 10,
            },
            select_lod,
        )
        .unwrap()
    };
    assert!(reopen_wider(west).is_none());
    assert!(reopen_wider(east).is_some());

    let mut edit = rows.clone();
    edit[2].pose.translation[0] = 40.0;
    let edited = snapshot("local-unselected-edit", edit, 0.25);
    assert!(reopen(&warm, &edited, west, request(4)).is_none());
    assert!(reopen(&warm, &edited, east, request(4)).is_some());
    let current = build(&edited, west, request(4));
    assert!(publish(&warm, &edited, &current, request(3)).is_err());
    let (vfs, world) = edited.source();
    let checks = std::cell::Cell::new(0);
    assert!(
        warm.publish_if_current(
            NodePacketSource {
                pages: &edited,
                resolver: &DonorResolver::new(vfs, world),
                recipe,
            },
            &current,
            request(4),
            select_lod,
            || {
                let calls = checks.get();
                checks.set(calls + 1);
                calls == 0
            },
        )
        .is_err()
    );
    assert!(reopen(&open(), &baseline, west, request(4)).is_some());
    let refreshed = publish(&warm, &edited, &current, request(4)).unwrap();
    assert!(refreshed.reused_body);
    assert_eq!(refreshed.stats.entries.written_entries, 2);
    assert_eq!(refreshed.identity, west_body.identity);
    assert_eq!(refreshed.body, west_body.body);
    assert!(publish(&warm, &edited, &current, request(4)).is_err());
    let refreshed_store = open();
    assert!(reopen(&refreshed_store, &edited, west, request(5)).is_some());
    assert!(reopen(&refreshed_store, &baseline, west, request(5)).is_none());

    let changed_asset = snapshot("changed-donor", rows.clone(), 0.5);
    assert!(reopen(&refreshed_store, &changed_asset, east, request(6)).is_none());
    let new_east = build(&changed_asset, east, request(6));
    let changed = publish(&refreshed_store, &changed_asset, &new_east, request(6)).unwrap();
    assert!(!changed.reused_body);
    assert_ne!(changed.identity.donors, west_body.identity.donors);
    assert!(reopen(&open(), &changed_asset, east, request(7)).is_some());

    let mut moved = rows;
    moved[0].pose.translation[0] = 320.0;
    let moved = snapshot("moved-between-parents", moved, 0.5);
    let latest = open();
    assert!(reopen(&latest, &moved, west, request(7)).is_none());
    assert!(reopen(&latest, &moved, east, request(7)).is_none());
    let west_empty = build(&moved, west, request(7));
    publish(&latest, &moved, &west_empty, request(7)).unwrap();
    assert!(
        reopen(&open(), &moved, west, request(8))
            .unwrap()
            .members()
            .is_empty()
    );
}

#[test]
fn forest_node_packet_batch_preserves_the_pack_until_every_parent_is_admitted() {
    use super::donors::{DonorRecipe, DonorResolver};
    use super::node_packet::codec::{self, NodePacketReadGrant, NodePacketSource};
    use super::node_packet::{NodePacket, NodePacketGrant, NodePacketRecipe};
    use super::service::{HlodProductService, HlodProductTarget, HlodPublicationGrant};

    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("derived");
    let world = world();
    let target = HlodProductTarget {
        world: world.id.clone(),
        space: SPACE.into(),
        profile: "forest-batch".into(),
        recipe: [2; 32],
    };
    let grant = HlodPublicationGrant {
        metadata_bytes: 16 << 10,
        product_bytes: 16 << 10,
        staged_product_bytes: 16 << 10,
        write_bytes: 64 << 10,
    };
    let open =
        |grant| HlodProductService::open_node_packets(&output, target.clone(), grant).unwrap();
    let snapshot = |name, rows| {
        let mut bodies = records(&world, scene(rows));
        bodies.insert(MODEL.into(), model(0.25));
        let vfs = Vfs::new(vec![pack(directory.path(), name, &bodies)]);
        PlacementPages::read(&vfs, world.clone(), SPACE).unwrap()
    };
    let bases = forest_bases(&["tree"]);
    let recipe = NodePacketRecipe {
        donor: DonorRecipe {
            name: "forest-batch",
            version: 1,
            profile: "test",
            tier: 0,
        },
        bases: &bases,
    };
    let lod = |_: &str| Some(0);
    let nodes = [0, 1, 2].map(|x| HlodNode::new(HlodLevel::Cell256, [x, 0]).unwrap());
    let [west, east, control] = nodes;
    let affected = [west, east];
    let mut rows = vec![
        forest_placement("moving-tree", "tree", [20.0, 20.0]),
        forest_placement("west-tree", "tree", [96.0, 20.0]),
        forest_placement("east-tree", "tree", [330.0, 20.0]),
        forest_placement("control-tree", "tree", [600.0, 20.0]),
    ];
    let base = snapshot("base", rows.clone());
    let (vfs, world) = base.source();
    let base_resolver = DonorResolver::new(vfs, world);
    let baseline = NodePacketSource {
        pages: &base,
        resolver: &base_resolver,
        recipe,
    };
    rows[0].pose.translation[0] = 300.0;
    let changed = snapshot("edited", rows);
    let (vfs, world) = changed.source();
    let changed_resolver = DonorResolver::new(vfs, world);
    let edited = NodePacketSource {
        pages: &changed,
        resolver: &changed_resolver,
        recipe,
    };
    let build = |source: NodePacketSource<'_>, parent, fence| {
        NodePacket::build(
            source.pages,
            source.resolver,
            parent,
            fence,
            source.recipe,
            lod,
            NodePacketGrant {
                shard_reads: &mut HlodReadBudget::new(16 << 10),
                max_rows: 8,
            },
        )
    };
    let read = NodePacketReadGrant {
        product_bytes: 16 << 10,
        max_rows: 8,
        working_bytes: 32 << 10,
    };
    let baseline_store = open(grant);
    let mut cold = baseline_store
        .prepare_batch(baseline, request(1), nodes)
        .unwrap();
    assert_eq!(
        cold.advance(1, lod, || true, |node| build(baseline, node, request(1)))
            .unwrap(),
        1
    );
    assert_eq!(cold.pending(), 2);
    assert_eq!(
        cold.advance(4, lod, || true, |node| build(baseline, node, request(1)))
            .unwrap(),
        2
    );
    let cold = cold
        .finish()
        .unwrap()
        .publish_if_current(request(1), || true)
        .unwrap();
    assert_eq!(cold.stats.entries.written_entries, 7);
    let control_body = cold.entries[2].body;
    let control_receipt_key = "hlod/world/coast/forest-batch/node-packets/256/2/0/receipt.json";
    let control_body_key = "hlod/world/coast/forest-batch/node-packets/256/2/0/packet.bin";
    let derived = Vfs::new(vec![Mount::packed(&output).unwrap()]);
    let control_receipt = derived
        .resource_fingerprint(control_receipt_key, 0)
        .unwrap()
        .fingerprint;

    let warm_store = open(grant);
    let mut warm = warm_store
        .prepare_batch(baseline, request(2), nodes)
        .unwrap();
    warm.advance(
        3,
        lod,
        || true,
        |node| {
            Ok(warm_store
                .reopen(baseline, node, request(2), read, lod)?
                .unwrap())
        },
    )
    .unwrap();
    let warm = warm
        .finish()
        .unwrap()
        .publish_if_current(request(2), || true)
        .unwrap();
    assert_eq!(warm.stats.catalog_bytes, 0);
    assert_eq!(warm.stats.entries.written_bytes, 0);
    assert!(warm.entries.iter().all(|entry| entry.reused_body));

    let one_product = affected
        .into_iter()
        .map(|parent| {
            let packet = build(edited, parent, request(3)).unwrap();
            let mut bytes = Vec::new();
            codec::write(&packet, &mut bytes, grant.product_bytes).unwrap();
            bytes.len() as u64
        })
        .max()
        .unwrap();
    let denied_store = open(HlodPublicationGrant {
        staged_product_bytes: one_product,
        ..grant
    });
    let mut denied = denied_store
        .prepare_batch(edited, request(3), affected)
        .unwrap();
    assert_eq!(
        denied
            .advance(1, lod, || true, |node| build(edited, node, request(3)))
            .unwrap(),
        1
    );
    assert!(
        denied
            .advance(1, lod, || true, |node| build(edited, node, request(3)))
            .is_err()
    );
    assert!(denied.finish().is_err());
    let intact = open(grant);
    for node in affected {
        assert!(
            intact
                .reopen(baseline, node, request(3), read, lod)
                .unwrap()
                .is_some()
        );
        assert!(
            intact
                .reopen(edited, node, request(3), read, lod)
                .unwrap()
                .is_none()
        );
    }

    let prepare = || {
        let mut batch = intact.prepare_batch(edited, request(3), affected).unwrap();
        assert_eq!(
            batch
                .advance(2, lod, || true, |node| build(edited, node, request(3)))
                .unwrap(),
            2
        );
        batch.finish().unwrap()
    };
    assert!(prepare().publish_if_current(request(4), || true).is_err());
    assert!(prepare().publish_if_current(request(3), || false).is_err());
    let published = prepare().publish_if_current(request(3), || true).unwrap();
    assert_eq!(published.stats.entries.written_entries, 5);
    assert!(
        published
            .entries
            .iter()
            .map(|entry| entry.parent)
            .eq(affected)
    );
    let latest = open(grant);
    for (parent, count) in [(west, 1), (east, 2), (control, 1)] {
        let packet = latest
            .reopen(edited, parent, request(4), read, lod)
            .unwrap()
            .unwrap();
        assert_eq!(packet.members().len(), count);
        assert_eq!(
            packet.members().iter().any(|row| row.id == "moving-tree"),
            parent == east
        );
    }
    let derived = Vfs::new(vec![Mount::packed(&output).unwrap()]);
    assert_eq!(
        derived
            .resource_fingerprint(control_body_key, 0)
            .unwrap()
            .fingerprint,
        control_body
    );
    assert_eq!(
        derived
            .resource_fingerprint(control_receipt_key, 0)
            .unwrap()
            .fingerprint,
        control_receipt
    );
}

fn plan(
    world: &Arc<NativeWorld>,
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
        request(generation),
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

fn request(generation: u64) -> HlodRequest {
    HlodRequest {
        source_generation: generation,
        sequence: generation,
    }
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
    let cold = cold.accept(request(1), None).unwrap();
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
    let added = added.accept(request(2), Some(&cold)).unwrap();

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
    let moved = moved.accept(request(3), Some(&added)).unwrap();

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
    let removed = removed.accept(request(4), Some(&moved)).unwrap();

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
    assert!(winner.accept(request(6), Some(&removed)).is_none());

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
        .accept(request(1), None)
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
    changed_world.test_edit(|header, _| header.meshes[0].bounds.max[0] += 1.0);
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
        .accept(request(1), None)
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
        request(1),
        None,
        &mut budget,
        read_base,
    )
    .unwrap()
    .accept(request(1), None)
    .unwrap();
    let plan = HlodPlan::for_resident(
        &world,
        HlodResidentPlacements::Edited {
            current: &current,
            predecessor: request(1),
            edits: &[HlodPlacementEdit {
                before: Some(&original),
                after: Some(&moved),
            }],
        },
        scope,
        request(2),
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
    assert_eq!(plan.predecessor(), Some(request(1)));
    assert!(plan.accept(request(2), Some(&baseline)).is_some());
}

#[test]
fn page_ingestion_resumes_without_rereading_completed_work() {
    let tmp = tempfile::tempdir().unwrap();
    let world = world();
    let mut positions: Vec<_> = (0..1025)
        .map(|id| placement(&format!("first-{id:04}"), "tree", 24.0))
        .collect();
    positions.push(placement("last", "rock", 280.0));
    let rows = records(&world, scene(positions));
    let vfs = Vfs::new(vec![pack(tmp.path(), "pages", &rows)]);
    let pages = PlacementPages::read(&vfs, world, SPACE).unwrap();
    let source = pages.pages();
    assert_eq!(source.len(), 3);
    assert_eq!(source[0].id.cell, source[1].id.cell);
    assert_ne!(source[1].id.cell, source[2].id.cell);
    let scope = HlodScope::all(true);
    let resolve =
        |base: &str, _: &mut HlodReadBudget| Ok(*blake3::hash(base.as_bytes()).as_bytes());
    let requested = request(1);
    let mut all_budget = HlodReadBudget::new(1 << 20);
    let unbounded =
        HlodPlan::for_pages(&pages, scope, requested, None, &mut all_budget, resolve).unwrap();
    let mut ingest =
        HlodPageIngestion::new(&pages, scope, requested, None, 1 << 20, resolve).unwrap();

    let mut budget = HlodReadBudget::new(source[0].byte_len() - 1);
    match ingest.advance(&mut budget).unwrap() {
        HlodPageProgress::Deferred {
            ingestion,
            key,
            required_bytes,
            exceeds_window: true,
        } => {
            assert_eq!(key, pages.page_key(source[0].id));
            assert_eq!(required_bytes, source[0].byte_len());
            assert_eq!(budget.used_bytes(), 0);
            ingest = ingestion;
        }
        _ => panic!("oversized next page must report its exact required grant"),
    }

    let mut charged = 0;
    for (current, next) in source.iter().zip(&source[1..]) {
        let mut budget = HlodReadBudget::new(current.byte_len());
        let HlodPageProgress::Deferred {
            ingestion,
            key,
            required_bytes,
            exceeds_window,
        } = ingest.advance(&mut budget).unwrap()
        else {
            panic!("this window can read only one page");
        };
        assert_eq!(key, pages.page_key(next.id));
        assert_eq!(required_bytes, next.byte_len());
        assert_eq!(exceeds_window, next.byte_len() > current.byte_len());
        assert_eq!(budget.used_bytes(), current.byte_len());
        charged += budget.used_bytes();
        ingest = ingestion;
    }
    let mut budget = HlodReadBudget::new(source[2].byte_len());
    let HlodPageProgress::Complete(resumed) = ingest.advance(&mut budget).unwrap() else {
        panic!("the last window completes the full current request");
    };
    assert_eq!(resumed.decoded_pages(), source.len());
    assert_eq!(charged + budget.used_bytes(), all_budget.used_bytes());
    let changed_signatures = |plan: &HlodPlan| {
        plan.changes()
            .iter()
            .map(|change| (change.id.clone(), change.fingerprint))
            .collect::<Vec<_>>()
    };
    assert_eq!(changed_signatures(&resumed), changed_signatures(&unbounded));
    assert!(resumed.accept(requested, None).is_some());
}

#[test]
fn cold_requests_with_the_same_source_have_separate_publication_identity() {
    let world = world();
    let initial = scene(vec![placement("tree", "tree", 16.0)]);
    let resolve = |_: &str, _: &mut HlodReadBudget| Ok([0; 32]);
    let first = HlodRequest {
        source_generation: 1,
        sequence: 3,
    };
    let current = HlodRequest {
        sequence: 4,
        ..first
    };
    let mut budget = HlodReadBudget::new(0);
    let old = HlodPlan::for_resident(
        &world,
        HlodResidentPlacements::Snapshot(&initial),
        HlodScope::all(true),
        first,
        None,
        &mut budget,
        resolve,
    )
    .unwrap();
    let new = HlodPlan::for_resident(
        &world,
        HlodResidentPlacements::Snapshot(&initial),
        HlodScope::all(false),
        current,
        None,
        &mut budget,
        resolve,
    )
    .unwrap();
    assert!(old.accept(current, None).is_none());
    assert!(new.accept(current, None).is_some());
}

#[test]
fn dependency_windows_keep_completed_dependencies() {
    let tmp = tempfile::tempdir().unwrap();
    let world = world();
    let rows = records(
        &world,
        scene(vec![
            placement("tree", "tree", 16.0),
            placement("rock", "rock", 24.0),
        ]),
    );
    let loose = tmp.path().join("overrides");
    fs::create_dir(&loose).unwrap();
    fs::write(loose.join("rock.dat"), b"rock").unwrap();
    fs::write(loose.join("rock-extra.dat"), b"more").unwrap();
    fs::write(loose.join("tree.dat"), b"tree").unwrap();
    let vfs = Vfs::new(vec![
        pack(tmp.path(), "pages", &rows),
        Mount::loose(&loose).unwrap(),
    ]);
    let pages = PlacementPages::read(&vfs, world, SPACE).unwrap();
    let mut consumed = Vec::new();
    let mut rock = None;
    let ingest = HlodPageIngestion::new(
        &pages,
        HlodScope::all(true),
        request(1),
        None,
        1 << 20,
        |base, budget| {
            let fingerprint = if base == "rock" {
                let first = match rock {
                    Some(first) => first,
                    None => {
                        let first = budget.fingerprint(&vfs, "rock.dat")?.digest;
                        rock = Some(first);
                        first
                    }
                };
                let second = budget.fingerprint(&vfs, "rock-extra.dat")?.digest;
                *blake3::Hasher::new()
                    .update(&first)
                    .update(&second)
                    .finalize()
                    .as_bytes()
            } else {
                budget.fingerprint(&vfs, "tree.dat")?.digest
            };
            consumed.push(base.to_owned());
            Ok(fingerprint)
        },
    )
    .unwrap();
    let mut page_budget = HlodReadBudget::new(pages.pages()[0].byte_len());
    let HlodPageProgress::Deferred {
        ingestion,
        key,
        required_bytes: 4,
        ..
    } = ingest.advance(&mut page_budget).unwrap()
    else {
        panic!("all page bytes fit, the first loose dependency must wait");
    };
    assert_eq!(key, "rock.dat");

    let mut asset_budget = HlodReadBudget::new(4);
    let HlodPageProgress::Deferred {
        ingestion,
        key,
        required_bytes: 4,
        exceeds_window: false,
    } = ingestion.advance(&mut asset_budget).unwrap()
    else {
        panic!("only the first resource of this dependency fits this window");
    };
    assert_eq!(key, "rock-extra.dat");
    assert_eq!(asset_budget.used_bytes(), 4);

    let mut asset_budget = HlodReadBudget::new(4);
    let HlodPageProgress::Deferred {
        ingestion,
        key,
        required_bytes: 4,
        exceeds_window: false,
    } = ingestion.advance(&mut asset_budget).unwrap()
    else {
        panic!("only the first dependency fits this window");
    };
    assert_eq!(key, "tree.dat");
    assert_eq!(asset_budget.used_bytes(), 4);

    let mut asset_budget = HlodReadBudget::new(4);
    let HlodPageProgress::Complete(plan) = ingestion.advance(&mut asset_budget).unwrap() else {
        panic!("the last dependency fits, completing the plan");
    };
    assert_eq!(plan.decoded_pages(), 1);
    assert_eq!(asset_budget.used_bytes(), 4);
    assert_eq!(consumed, ["rock", "tree"]);
}

#[test]
fn duplicate_ids_fail_across_changed_and_cached_packed_cells() {
    let tmp = tempfile::tempdir().unwrap();
    let world = world();
    let first = placement("duplicate", "rock", 24.0);
    let second = placement("duplicate", "rock", 280.0);
    let original = records(&world, scene(vec![first.clone()]));
    let baseline = pack(tmp.path(), "original", &original);
    let mut budget = HlodReadBudget::new(1 << 20);
    let accepted = plan(&world, vec![baseline.clone()], None, 1, &mut budget)
        .unwrap()
        .accept(request(1), None)
        .unwrap();

    // A stale mod can introduce a formerly used ID in a new owner without changing
    // the original page body. Each page independently still passes its validator.
    let bad = records(&world, scene(vec![first, second]));
    let overlay = pack(
        tmp.path(),
        "duplicate",
        bad.iter()
            .filter(|(key, value)| original.get(*key) != Some(*value)),
    );
    let vfs = Vfs::new(vec![baseline.clone(), overlay.clone()]);
    let pages = PlacementPages::read(&vfs, world.clone(), SPACE).unwrap();
    let changed_page = &pages.pages()[1];
    assert_eq!(changed_page.id.cell, [1, 0]);
    let mut warm_budget = HlodReadBudget::new(changed_page.byte_len());
    let warm = plan(
        &world,
        vec![baseline.clone(), overlay.clone()],
        Some(&accepted),
        2,
        &mut warm_budget,
    );
    let cold = plan(&world, vec![baseline, overlay], None, 2, &mut budget);
    for result in [cold, warm] {
        assert!(matches!(result, Err(WorldError::Invalid(message))
            if message.contains("duplicate placement ID duplicate") && message.contains("[0, 0] and [1, 0]")));
    }
    assert_eq!(warm_budget.used_bytes(), changed_page.byte_len());

    let selected = HlodPlan::for_pages(
        &pages,
        HlodScope::rectangle([0, 0], [0, 0], false).unwrap(),
        request(3),
        Some(&accepted),
        &mut HlodReadBudget::new(0),
        |_, _| Ok([0; 32]),
    )
    .unwrap();
    assert_eq!(selected.decoded_pages(), 0);
    assert!(selected.accept(request(3), Some(&accepted)).is_some());
}

#[test]
fn resident_placement_ids_are_checked_across_all_selected_cells() {
    let world = world();
    let original = placement("resident", "rock", 24.0);
    let duplicate = placement("resident", "rock", 280.0);
    let initial = scene(vec![original.clone()]);
    let current = scene(vec![original, duplicate.clone()]);
    let scope = HlodScope::all(true);
    let mut budget = HlodReadBudget::new(0);
    let resolve = |_: &str, _: &mut HlodReadBudget| Ok([0; 32]);
    let accepted = HlodPlan::for_resident(
        &world,
        HlodResidentPlacements::Snapshot(&initial),
        scope,
        request(1),
        None,
        &mut budget,
        resolve,
    )
    .unwrap()
    .accept(request(1), None)
    .unwrap();

    let edits = [HlodPlacementEdit {
        before: None,
        after: Some(&duplicate),
    }];
    for (source, previous) in [
        (HlodResidentPlacements::Snapshot(&current), None),
        (
            HlodResidentPlacements::Edited {
                current: &current,
                predecessor: request(1),
                edits: &edits,
            },
            Some(&accepted),
        ),
    ] {
        assert!(matches!(
            HlodPlan::for_resident(&world, source, scope, request(2), previous, &mut budget, resolve),
            Err(WorldError::Invalid(message)) if message.contains("duplicate placement ID resident")
        ));
    }
}

#[test]
fn persisted_cache_reopens_for_a_new_owner_and_reconciles_packed_moves() {
    use HlodGroupCell::{Cell, Parent};
    use cache::HlodPlacementCache;

    const KEY: &str = "hlod/coast/placement-cache.bin";
    const METADATA_BYTES: u64 = 1 << 20;
    let temp = tempfile::tempdir().unwrap();
    let world = world();
    let keeper = placement("keeper", "rock", 288.0);
    let initial = records(
        &world,
        scene(vec![placement("moved", "rock", -20.0), keeper.clone()]),
    );
    let original = pack(temp.path(), "original", &initial);
    let scope = HlodScope::rectangle([-1, 0], [1, 0], true).unwrap();
    let fingerprint = |_: &str, _: &mut HlodReadBudget| Ok([5; 32]);

    let bytes = {
        let pages =
            PlacementPages::read(&Vfs::new(vec![original.clone()]), world.clone(), SPACE).unwrap();
        let owner = request(93);
        let mut budget = HlodReadBudget::new(1 << 20);
        let cold =
            HlodPlan::for_pages(&pages, scope, owner, None, &mut budget, fingerprint).unwrap();
        assert_eq!(cold.decoded_pages(), 2);
        HlodPlacementCache::encode(&cold.accept(owner, None).unwrap(), METADATA_BYTES).unwrap()
    };
    let cache_pack = pack(
        temp.path(),
        "derived",
        &BTreeMap::from([(KEY.to_owned(), bytes.clone())]),
    );
    let derived = Vfs::new(vec![cache_pack]);
    assert!(HlodPlacementCache::read(&derived, KEY, bytes.len() as u64 - 1).is_err());
    let reopened = HlodPlacementCache::read(&derived, KEY, bytes.len() as u64).unwrap();

    let new_owner = request(1);
    let pages =
        PlacementPages::read(&Vfs::new(vec![original.clone()]), world.clone(), SPACE).unwrap();
    let mut zero = HlodReadBudget::new(0);
    let HlodPageProgress::Complete(warm) = reopened
        .ingest(&pages, scope, new_owner, 1 << 20, fingerprint)
        .unwrap()
        .advance(&mut zero)
        .unwrap()
    else {
        panic!("exact current packed receipts need no placement body reads");
    };
    assert!(warm.changes().is_empty());
    assert_eq!(warm.decoded_pages(), 0);
    assert_eq!(zero.used_bytes(), 0);
    assert_eq!(warm.predecessor(), None);
    let current = warm.accept(new_owner, None).unwrap();
    assert_eq!(
        HlodPlacementCache::encode(&current, bytes.len() as u64).unwrap(),
        bytes
    );
    assert!(HlodPlacementCache::encode(&current, bytes.len() as u64 - 1).is_err());

    let changed = records(
        &world,
        scene(vec![placement("moved", "rock", 24.0), keeper]),
    );
    let delta = pack(
        temp.path(),
        "move",
        changed
            .iter()
            .filter(|(key, value)| initial.get(*key) != Some(*value)),
    );
    let pages =
        PlacementPages::read(&Vfs::new(vec![original, delta]), world.clone(), SPACE).unwrap();
    let current_request = HlodRequest {
        source_generation: 2,
        sequence: 1,
    };
    let body = pages
        .pages()
        .iter()
        .find(|page| page.id.cell == [0, 0])
        .unwrap();
    let mut page_budget = HlodReadBudget::new(body.byte_len());
    let HlodPageProgress::Complete(moved) = reopened
        .ingest(&pages, scope, current_request, body.byte_len(), fingerprint)
        .unwrap()
        .advance(&mut page_budget)
        .unwrap()
    else {
        panic!("only the changed page requires a payload read");
    };
    assert_eq!(moved.decoded_pages(), 1);
    assert_eq!(page_budget.used_bytes(), body.byte_len());
    assert_eq!(moved.predecessor(), None);
    assert_eq!(moved.changes()[0].id.cell, Cell([-1, 0]));
    assert_eq!(moved.changes()[0].fingerprint, None);
    assert!(
        moved
            .changes()
            .iter()
            .any(|change| change.id.cell == Parent([-1, 0]) && change.fingerprint.is_none())
    );
    let current = moved.accept(current_request, None).unwrap();
    let group = |cell| HlodGroupId {
        world: world.id.clone(),
        space: SPACE.to_owned(),
        cell,
    };
    assert_eq!(current.group_fingerprint(&group(Cell([-1, 0]))), None);
    assert!(current.group_fingerprint(&group(Cell([0, 0]))).is_some());
}

#[test]
fn persisted_cache_rejects_outdated_versions_corruption_and_stale_page_winners() {
    use cache::HlodPlacementCache;

    let temp = tempfile::tempdir().unwrap();
    let world = world();
    let rows = records(&world, scene(vec![placement("rock", "rock", 24.0)]));
    let base = pack(temp.path(), "world", &rows);
    let mut budget = HlodReadBudget::new(1 << 20);
    let snapshot = plan(&world, vec![base.clone()], None, 1, &mut budget)
        .unwrap()
        .accept(request(1), None)
        .unwrap();
    let bytes = HlodPlacementCache::encode(&snapshot, 1 << 20).unwrap();
    let mut stale_version = bytes.clone();
    stale_version[8..12].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        HlodPlacementCache::decode(&stale_version, 1 << 20),
        Err(WorldError::Version {
            found: 0,
            expected: 1,
            ..
        })
    ));
    assert!(HlodPlacementCache::decode(&bytes[..bytes.len() - 1], 1 << 20).is_err());
    let mut damaged = bytes.clone();
    *damaged.last_mut().unwrap() ^= 1;
    assert!(HlodPlacementCache::decode(&damaged, 1 << 20).is_err());
    let mut bad_count = bytes.clone();
    // Header, two length-prefixed scope IDs, and unbounded-scope flags.
    let count = 12 + 4 + world.id.len() + 4 + SPACE.len() + 1;
    bad_count[count..count + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    let end = bad_count.len() - blake3::OUT_LEN;
    let digest = blake3::hash(&bad_count[..end]);
    bad_count[end..].copy_from_slice(digest.as_bytes());
    assert!(matches!(
        HlodPlacementCache::decode(&bad_count, 1 << 20),
        Err(WorldError::Invalid(message)) if message.contains("list length")
    ));

    let cache = HlodPlacementCache::decode(&bytes, 1 << 20).unwrap();
    let source = Vfs::new(vec![base.clone()]);
    let pages = PlacementPages::read(&source, world.clone(), SPACE).unwrap();
    let key = pages.page_key(pages.pages()[0].id);
    let mut stale_body = rows[&key].clone();
    stale_body[0] = b' ';
    let overlay = pack(
        temp.path(),
        "stale-body",
        &BTreeMap::from([(key, stale_body)]),
    );
    let pages = PlacementPages::read(&Vfs::new(vec![base, overlay]), world.clone(), SPACE).unwrap();
    let ingestion = cache
        .ingest(&pages, HlodScope::all(true), request(2), 1 << 20, |_, _| {
            Ok([0; 32])
        })
        .unwrap();
    assert!(
        matches!(ingestion.advance(&mut HlodReadBudget::new(0)), Err(WorldError::Invalid(message))
        if message.contains("placement body disagrees with its current index"))
    );
}

fn compile_instance_product(
    pages: &PlacementPages,
    job: &service::HlodProductJob,
    writer: &mut dyn std::io::Write,
) -> Result<(), WorldError> {
    let mut instances = BTreeMap::<String, Vec<Placement>>::new();
    for page in pages.pages().iter().filter(|receipt| {
        let cell = receipt.id.cell;
        match job.id.cell {
            HlodGroupCell::Cell(owner) => cell == owner,
            HlodGroupCell::Parent(owner) => cell.map(|axis| axis.div_euclid(2)) == owner,
        }
    }) {
        for placement in pages.read_page(page.id)? {
            instances
                .entry(placement.base.clone())
                .or_default()
                .push(placement);
        }
    }
    for rows in instances.values_mut() {
        rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    }
    serde_json::to_writer(writer, &instances).map_err(|source| WorldError::Json {
        record: "HLOD native instance product fixture",
        source,
    })
}

fn product_target(world: &NativeWorld) -> service::HlodProductTarget {
    service::HlodProductTarget {
        world: world.id.clone(),
        space: SPACE.to_owned(),
        profile: "instance-fixture".into(),
        recipe: *blake3::hash(b"native-instance-test-v1").as_bytes(),
    }
}

fn publication_grant() -> service::HlodPublicationGrant {
    service::HlodPublicationGrant {
        metadata_bytes: 1 << 20,
        product_bytes: 1 << 20,
        staged_product_bytes: 1 << 20,
        write_bytes: 4 << 20,
    }
}

fn reconcile_products(
    service: &service::HlodProductService,
    pages: &PlacementPages,
    request: HlodRequest,
    budget: &mut HlodReadBudget,
) -> HlodPlan {
    // This actual fixture representation consumes placements grouped by base. It
    // has no terrain, mesh-payload or material inputs beyond named bases.
    let HlodPageProgress::Complete(plan) = service
        .ingest(
            pages,
            HlodScope::all(true),
            request,
            None,
            1 << 20,
            |_, _| Ok([0; 32]),
        )
        .unwrap()
        .advance(budget)
        .unwrap()
    else {
        panic!("fixture source fits its byte grant");
    };
    plan
}

fn placement_only_product_inputs(
    _: &HlodGroupId,
    _: [u8; 32],
) -> Result<Option<[u8; 32]>, WorldError> {
    Ok(Some(*blake3::hash(b"placement-only-fixture").as_bytes()))
}

fn prepare_instance_build(
    service: &service::HlodProductService,
    pages: &PlacementPages,
    request: HlodRequest,
    budget: &mut HlodReadBudget,
) -> service::HlodBuild {
    let plan = reconcile_products(service, pages, request, budget);
    service
        .prepare(plan, placement_only_product_inputs)
        .unwrap()
}

#[test]
fn native_product_service_reopens_warm_and_publishes_move_tombstones() {
    use HlodGroupCell::{Cell, Parent};
    use service::HlodProductService;

    let root = tempfile::tempdir().unwrap();
    let output = root.path().join("derived");
    let world = world();
    let keeper = placement("unchanged", "rock", 550.0);
    let original_rows = records(
        &world,
        scene(vec![placement("mover", "rock", -20.0), keeper.clone()]),
    );
    let source = pack(root.path(), "source", &original_rows);
    let pages =
        PlacementPages::read(&Vfs::new(vec![source.clone()]), world.clone(), SPACE).unwrap();
    let target = product_target(&world);
    let grant = publication_grant();
    let cold_service = HlodProductService::open(&output, target.clone(), grant).unwrap();
    let mut budget = HlodReadBudget::new(1 << 20);
    let cold_request = request(1);
    let plan = reconcile_products(&cold_service, &pages, cold_request, &mut budget);
    assert_eq!(plan.decoded_pages(), 2);
    let mut cold = cold_service
        .prepare(plan, placement_only_product_inputs)
        .unwrap();
    assert_eq!(cold.pending(), 4);
    let mut order = Vec::new();
    while cold.pending() > 0 {
        assert_eq!(
            cold.advance(1, |job, writer| {
                order.push(job.id.cell);
                compile_instance_product(&pages, job, writer)
            })
            .unwrap(),
            1
        );
    }
    assert_eq!(
        order,
        [Cell([-1, 0]), Cell([2, 0]), Parent([-1, 0]), Parent([1, 0])]
    );
    let cold = cold.publish(cold_request, None).unwrap();
    assert_eq!(cold.built, 4);
    assert_eq!(cold.reused, 0);
    assert_ne!(cold.stats.entries.written_bytes, 0);
    let old = Vfs::new(vec![Mount::packed(&output).unwrap()]);
    let old_key = cold_service.product_key(Cell([-1, 0]));
    let before = old.read(&old_key).unwrap();
    let product: BTreeMap<String, Vec<Placement>> = serde_json::from_slice(&before).unwrap();
    assert_eq!(product["rock"][0].id, "mover");
    assert_eq!(product["rock"][0].pose.translation[0], -20.0);
    assert_eq!(
        cold.products[0].fingerprint(),
        old.resource_fingerprint(&old_key, 0).unwrap().fingerprint
    );

    let warm_service = HlodProductService::open(&output, target.clone(), grant).unwrap();
    let warm_request = HlodRequest {
        source_generation: 1,
        sequence: 2,
    };
    let mut zero = HlodReadBudget::new(0);
    let plan = reconcile_products(&warm_service, &pages, warm_request, &mut zero);
    assert_eq!(plan.decoded_pages(), 0);
    assert_eq!(zero.used_bytes(), 0);
    let mut warm = warm_service
        .prepare(plan, placement_only_product_inputs)
        .unwrap();
    assert_eq!(warm.pending(), 0);
    assert_eq!(
        warm.advance(4, |_, _| panic!("unchanged case must schedule no builder"))
            .unwrap(),
        0
    );
    let warm = warm.publish(warm_request, None).unwrap();
    assert_eq!((warm.built, warm.reused), (0, 4));
    assert_eq!(
        (warm.stats.entries.written_bytes, warm.stats.catalog_bytes),
        (0, 0)
    );
    assert_eq!(warm.products, cold.products);

    let moved_rows = records(
        &world,
        scene(vec![placement("mover", "rock", 24.0), keeper]),
    );
    let delta = pack(
        root.path(),
        "move",
        moved_rows
            .iter()
            .filter(|(key, value)| original_rows.get(*key) != Some(*value)),
    );
    let next_pages =
        PlacementPages::read(&Vfs::new(vec![source, delta]), world.clone(), SPACE).unwrap();
    let move_service = HlodProductService::open(&output, target, grant).unwrap();
    let current_request = request(3);
    let plan = reconcile_products(&move_service, &next_pages, current_request, &mut budget);
    assert_eq!(plan.decoded_pages(), 1);
    let mut moved = move_service
        .prepare(plan, placement_only_product_inputs)
        .unwrap();
    assert_eq!(moved.pending(), 2);
    assert_eq!(
        moved
            .advance(5, |job, writer| compile_instance_product(
                &next_pages,
                job,
                writer
            ))
            .unwrap(),
        2
    );
    let moved = moved.publish(current_request, None).unwrap();
    assert_eq!(
        (moved.built, moved.reused, moved.stats.removed_entries),
        (2, 2, 2)
    );
    let current = Vfs::new(vec![Mount::packed(&output).unwrap()]);
    assert_eq!(
        current.resource_len(&old_key).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(old.read(&old_key).unwrap(), before);
    let new_key = move_service.product_key(Cell([0, 0]));
    let new: BTreeMap<String, Vec<Placement>> =
        serde_json::from_slice(&current.read(&new_key).unwrap()).unwrap();
    assert_eq!(new["rock"][0].id, "mover");
    assert_eq!(new["rock"][0].pose.translation[0], 24.0);
    let keeper_key = move_service.product_key(Cell([2, 0]));
    assert_eq!(
        old.resource_fingerprint(&keeper_key, 0)
            .unwrap()
            .fingerprint,
        current
            .resource_fingerprint(&keeper_key, 0)
            .unwrap()
            .fingerprint
    );
}

#[test]
fn native_product_service_blocks_partial_stale_and_losing_publications() {
    use service::HlodProductService;

    let root = tempfile::tempdir().unwrap();
    let output = root.path().join("derived");
    let world = world();
    let rows = records(&world, scene(vec![placement("tree", "tree", 16.0)]));
    let pages = PlacementPages::read(
        &Vfs::new(vec![pack(root.path(), "source", &rows)]),
        world.clone(),
        SPACE,
    )
    .unwrap();
    let target = product_target(&world);
    let grant = publication_grant();
    let mut read = HlodReadBudget::new(1 << 20);
    let current = request(1);

    let small = HlodProductService::open(
        &output,
        target.clone(),
        service::HlodPublicationGrant {
            product_bytes: 1,
            ..grant
        },
    )
    .unwrap();
    let plan = reconcile_products(&small, &pages, current, &mut read);
    let mut partial = small.prepare(plan, placement_only_product_inputs).unwrap();
    assert!(
        partial
            .advance(1, |job, writer| compile_instance_product(
                &pages, job, writer
            ))
            .is_err()
    );
    assert_eq!(partial.pending(), 2);
    assert!(partial.publish(current, None).is_err());
    assert!(!output.exists());

    let first = HlodProductService::open(&output, target.clone(), grant).unwrap();
    let second = HlodProductService::open(&output, target.clone(), grant).unwrap();
    let stale_request = HlodRequest {
        sequence: current.sequence + 1,
        ..current
    };
    let mut stale = prepare_instance_build(&first, &pages, stale_request, &mut read);
    stale
        .advance(2, |job, writer| {
            compile_instance_product(&pages, job, writer)
        })
        .unwrap();
    assert!(stale.publish(current, None).is_err());
    assert!(!output.exists());

    let mut loser = prepare_instance_build(&second, &pages, current, &mut read);
    let mut winner = prepare_instance_build(&first, &pages, current, &mut read);
    winner
        .advance(2, |job, writer| {
            compile_instance_product(&pages, job, writer)
        })
        .unwrap();
    loser
        .advance(2, |job, writer| {
            compile_instance_product(&pages, job, writer)
        })
        .unwrap();
    let winner = winner.publish(current, None).unwrap();
    assert!(matches!(loser.publish(current, None),
        Err(WorldError::Io { source, .. }) if source.kind() == std::io::ErrorKind::WouldBlock));
    let reopened = HlodProductService::open(&output, target, grant).unwrap();
    let request = HlodRequest {
        sequence: current.sequence + 1,
        ..current
    };
    let plan = reconcile_products(&reopened, &pages, request, &mut HlodReadBudget::new(0));
    let check = reopened
        .prepare(plan, placement_only_product_inputs)
        .unwrap();
    assert_eq!(check.pending(), 0);
    assert_eq!(
        check.publish(request, None).unwrap().products,
        winner.products
    );
}
