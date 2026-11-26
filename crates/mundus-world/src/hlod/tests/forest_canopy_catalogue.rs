use super::*;
use crate::hlod::donors::{
    DonorCoverage, DonorMaterial, DonorRecipe, DonorResolver, DonorSelection,
};
use crate::hlod::forest_canopy::FOREST_CANOPY_RECIPE_KEY;
use crate::hlod::node_packet::NodePacketRecipe;
use crate::hlod::node_packet::codec::NodePacketSource;
use crate::hlod::service::{HlodProductService, HlodProductTarget, HlodPublicationGrant};

#[test]
fn standalone_canopy_catalogue_retains_unedited_regions_without_tier_receipts() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let world = world();
    let snapshot = |name, x| {
        let mut bodies = records(
            &world,
            scene(vec![
                placement("west", "tree", x),
                placement("east", "tree", 300.0),
            ]),
        );
        bodies.insert(MODEL.into(), model(0.25));
        bodies.insert(FOREST_CANOPY_RECIPE_KEY.into(), b"canopy recipe".to_vec());
        PlacementPages::read(
            &Vfs::new(vec![pack(root, name, &bodies)]),
            world.clone(),
            SPACE,
        )
        .unwrap()
    };
    let pages = snapshot("original", 18.0);
    let bases = forest_bases(&["tree"]);
    let recipe = NodePacketRecipe {
        donor: DonorRecipe {
            name: "node-packet",
            version: 1,
            profile: "test",
            tier: 0,
        },
        bases: &bases,
    };
    let resolver = DonorResolver::new(pages.source().0, pages.source().1);
    let DonorCoverage::Resolved(donors) = resolver
        .resolve(
            DonorMaterial::FullSurface,
            recipe.donor,
            [DonorSelection {
                base: "tree",
                mesh_lod: 0,
                texture_first_mip: 0,
            }],
            &mut HlodReadBudget::new(0),
        )
        .unwrap()
    else {
        panic!("test donor must resolve")
    };
    let donor = donors.inputs()[0].build_fingerprint();
    let target = HlodProductTarget {
        world: "world".into(),
        space: SPACE.into(),
        profile: "test".into(),
        recipe: [3; 32],
    };
    let fingerprint = |bytes: &[u8]| {
        json!({
            "len": bytes.len(), "digest": *blake3::hash(bytes).as_bytes()
        })
    };
    let mut mesh = [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect::<Vec<_>>();
    mesh.extend([0, 1, 2].into_iter().flat_map(u32::to_le_bytes));
    let mut derived = BTreeMap::new();
    let regions = [0, 1].map(|x| {
        let page = pages.pages().iter().find(|page| page.id.cell == [x, 0]).unwrap();
        let body = pages.page_fingerprint(page.id, 0).unwrap().fingerprint;
        let key = format!("hlod/world/coast/test/canopy-v2/256/{x}/0/canopy.bin");
        derived.insert(key.clone(), mesh.clone());
        let origin = x as f32 * 256.0;
        let source_bounds = json!({"min": [origin, -1.0, -1.0], "max": [origin+256.0, 2.0, 128.0]});
        json!({
            "width": 256, "cell": [x, 0], "source_bounds": source_bounds,
            "mesh": {"key": key, "body": fingerprint(&mesh), "vertices": 3, "indices": 3,
                "origin": [origin, 0.0, 0.0], "bounds": {"min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 1.0]}},
            "quality": {"sample_spacing_meters": 3.0, "directions": 4,
                "worst_missing_coverage": 0.0, "worst_added_coverage": 0.0,
                "min_world_units_per_texel": 6.0, "light_elevation_degrees": [0.0, 90.0]},
            "fingerprint": fingerprint(&[x as u8]),
            "cells": [{"cell": [x, 0], "bounds": source_bounds,
                "pages": [{"shard": page.id.shard, "body": {"len": body.len, "digest": body.digest}}],
                "bases": [{"id": "tree", "rows": 1}]}],
            "donors": [{"id": "tree", "fingerprint": donor}],
        })
    });
    let catalogue = serde_json::to_vec(&json!({
        "version": 1, "target": target, "recipe": fingerprint(b"canopy recipe"), "regions": regions
    }))
    .unwrap();
    let catalogue_len = catalogue.len() as u64;
    derived.insert(
        "hlod/world/coast/test/canopy-catalogue.json".into(),
        catalogue,
    );
    pack(root, "cache", &derived);
    let store = HlodProductService::open_node_packets(
        &root.join("cache"),
        target,
        HlodPublicationGrant {
            metadata_bytes: 1 << 16,
            product_bytes: 1 << 16,
            staged_product_bytes: 1 << 16,
            write_bytes: 1 << 16,
        },
    )
    .unwrap();
    let read = |pages: &PlacementPages| {
        let resolver = DonorResolver::new(pages.source().0, pages.source().1);
        store
            .canopy_catalogue(
                NodePacketSource {
                    pages,
                    resolver: &resolver,
                    recipe,
                },
                catalogue_len,
            )
            .unwrap()
            .unwrap()
    };
    assert_eq!(store.canopy_catalogue_bytes().unwrap(), Some(catalogue_len));
    assert_eq!(read(&pages).regions().len(), 2);
    let edited = snapshot("edited", 22.0);
    let current = read(&edited);
    assert_eq!(current.source_index(), edited.index_fingerprint());
    let [unaffected] = current.regions() else {
        panic!("the west region must be withdrawn")
    };
    assert_eq!(unaffected.node().xz(), [1, 0]);
    assert_eq!(unaffected.cells()[0].bases[0].rows, 1);
    assert_eq!(
        store
            .read_canopy_region_mesh(unaffected, 48)
            .unwrap()
            .indices,
        [0, 1, 2]
    );
}
