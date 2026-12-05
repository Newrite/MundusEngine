use std::{collections::BTreeSet, sync::Arc};

use mundus_world::{
    CookOptions, SpaceScene, TerrainLod, TerrainProduct, USER_LAYER_FORMAT_VERSION, USER_LAYER_KEY,
    WORLD_INDEX_KEY, WorldIndex,
};

use super::*;

const ROOM: &str = "courtyard";

fn fixture() -> (NativeWorld, Terrain) {
    let mut index: WorldIndex = serde_json::from_slice(include_bytes!(
        "../../../../data/portal-lab/world/portal-lab/index.json"
    ))
    .unwrap();
    index.record_bases.clear();
    let world = NativeWorld::new(Arc::new(index), Arc::default()).unwrap();
    let scene: SpaceScene = serde_json::from_slice(include_bytes!(
        "../../../../data/portal-lab/world/portal-lab/spaces/courtyard.json"
    ))
    .unwrap();
    (world, scene.terrain.unwrap())
}

fn products(prepared: &PreparedTerrain) -> BTreeMap<String, ProductReceipt> {
    let manifest: Manifest =
        serde_json::from_slice(&prepared.vfs.read(INDEX_KEY).unwrap()).unwrap();
    manifest.rooms[ROOM].products.clone()
}

fn fine_changes(
    before: &BTreeMap<String, ProductReceipt>,
    after: &BTreeMap<String, ProductReceipt>,
    differs: impl Fn(&ProductReceipt, &ProductReceipt) -> bool,
) -> BTreeSet<String> {
    after
        .iter()
        .filter(|(key, next)| key.ends_with("-fine.terrain") && differs(&before[*key], next))
        .map(|(key, _)| key.clone())
        .collect()
}

fn fine_keys(coords: &[[u32; 2]]) -> BTreeSet<String> {
    coords
        .iter()
        .map(|&coord| TerrainLayout::key(ROOM, coord, TerrainLod::Fine))
        .collect()
}

#[test]
fn offline_paint_reuses_geometry_after_a_cold_and_warm_cook() {
    let (world, _) = fixture();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let source = Vfs::new(vec![Mount::loose(&source).unwrap()]);
    let directory = tempfile::tempdir().unwrap();
    let cook = |paint: Vec<serde_json::Value>| {
        let mut cache = ProductCache::open(directory.path().to_owned()).unwrap();
        let mut pages = BTreeMap::new();
        let layer = serde_json::json!({
            "version": USER_LAYER_FORMAT_VERSION,
            "world": world.id,
            "terrain_paint": paint,
            "terrain_heights": [],
            "portals": [],
            "placements": [],
            "suns": [],
        });
        CookOptions::default()
            .cook_cached_to(
                |key| {
                    if key == WORLD_INDEX_KEY {
                        return Ok(serde_json::to_vec(world.source_header().as_ref()).unwrap());
                    }
                    if key == USER_LAYER_KEY {
                        return Ok(serde_json::to_vec(&layer).unwrap());
                    }
                    let bytes = source.read(key)?;
                    if world.spaces.iter().any(|space| space.scene == key) {
                        let mut scene: SpaceScene = serde_json::from_slice(&bytes).unwrap();
                        scene.placements.clear();
                        return Ok(serde_json::to_vec(&scene).unwrap());
                    }
                    Ok(bytes)
                },
                |key, bytes| {
                    if key.ends_with(".terrain") {
                        pages.insert(key.to_owned(), bytes.to_vec());
                    }
                    Ok(())
                },
                |_, _| Ok(()),
                &mut cache,
            )
            .unwrap();
        (cache, pages)
    };
    let (cold, baseline) = cook(vec![]);
    assert!(cold.terrain_geometry.built > 0);
    let (warm, same) = cook(vec![]);
    assert_eq!(baseline, same);
    assert_eq!(warm.terrain_pages.built + warm.terrain_tiles.built, 0);
    assert_eq!(warm.terrain_geometry.reused + warm.terrain_paint.reused, 0);

    let (edited, painted) = cook(vec![serde_json::json!({
        "space": ROOM, "coordinate": [15, 8], "material": 7,
    })]);
    assert_eq!(edited.terrain_geometry.built, 0);
    assert!(edited.terrain_geometry.reused > 0);
    assert!(edited.terrain_paint.built > 0);
    let changed = painted
        .iter()
        .filter(|(key, bytes)| baseline[*key] != **bytes)
        .map(|(key, _)| key.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        changed
            .iter()
            .filter(|key| key.ends_with("-fine.terrain"))
            .cloned()
            .collect::<BTreeSet<_>>(),
        fine_keys(&[[0, 0]])
    );
    for key in changed {
        for (before, after) in baseline[&key]
            .chunks_exact(18)
            .zip(painted[&key].chunks_exact(18))
        {
            assert_eq!(before[..16], after[..16]);
        }
    }
}

#[test]
fn installed_terrain_keeps_height_halo_and_paint_local_across_generations() {
    let (world, mut terrain) = fixture();
    let base_vfs = Vfs::new(vec![]);
    let cache = tempfile::tempdir().unwrap();
    let prepare = |terrain: &Terrain| {
        prepare_fields(&base_vfs, &world, [(ROOM, terrain)], cache.path()).unwrap()
    };
    let base = prepare(&terrain);
    let warm = prepare(&terrain);
    assert_eq!(warm.stats.geometry_built, 0);
    assert_eq!(warm.stats.paint_built, 0);
    assert_eq!(warm.stats.pages_published, 0);
    assert_eq!(warm.stats.pages_reused, base.stats.pages_published);
    let before = products(&base);

    let index = 8 * terrain.dimensions[0] as usize + 15;
    terrain.samples[index].height += 0.125;
    let raised = prepare(&terrain);
    let after_height = products(&raised);
    assert_eq!(raised.stats.paint_built, 0);
    assert_eq!(
        fine_changes(&before, &after_height, |a, b| a.proof.geometry
            != b.proof.geometry),
        fine_keys(&[[0, 0], [1, 0]])
    );
    assert!(
        after_height
            .iter()
            .all(|(key, product)| before[key].proof.paint == product.proof.paint)
    );

    terrain.samples[index].material ^= 3;
    let painted = prepare(&terrain);
    let after_paint = products(&painted);
    assert_eq!(painted.stats.geometry_built, 0);
    assert_eq!(
        fine_changes(&after_height, &after_paint, |a, b| a.body != b.body),
        fine_keys(&[[0, 0]])
    );
    assert!(
        after_paint
            .iter()
            .all(|(key, product)| after_height[key].proof.geometry == product.proof.geometry)
    );

    let corner = 16 * terrain.dimensions[0] as usize + 16;
    terrain.samples[corner].height += 0.25;
    let corner_raised = prepare(&terrain);
    let after_corner_height = products(&corner_raised);
    let four = fine_keys(&[[0, 0], [1, 0], [0, 1], [1, 1]]);
    assert_eq!(corner_raised.stats.paint_built, 0);
    assert_eq!(
        fine_changes(&after_paint, &after_corner_height, |a, b| a.body != b.body),
        four
    );

    terrain.samples[corner].material ^= 3;
    let corner_painted = prepare(&terrain);
    assert_eq!(corner_painted.stats.geometry_built, 0);
    assert_eq!(
        fine_changes(&after_corner_height, &products(&corner_painted), |a, b| a
            .body
            != b.body),
        four
    );
    let layout = &corner_painted.layouts[ROOM];
    for product in layout.products() {
        let legacy = match product {
            TerrainProduct::Page { coord, lod } => layout.build_page(&terrain, coord, lod),
            TerrainProduct::Tile(tile) => layout.build_tile(&terrain, tile, 0),
        }
        .unwrap()
        .encode();
        assert_eq!(corner_painted.vfs.read(&product.key(ROOM)).unwrap(), legacy);
    }

    let key = TerrainLayout::key(ROOM, [0, 0], TerrainLod::Fine);
    let removed = prepare_fields(&base_vfs, &world, [], cache.path()).unwrap();
    assert_eq!(removed.stats.pages_removed, before.len());
    assert!(removed.layouts.is_empty());
    assert_eq!(
        removed.vfs.read(&key).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        Body::from(ResourceFingerprint::from_bytes(
            &base.vfs.read(&key).unwrap()
        )),
        before[&key].body
    );
}
