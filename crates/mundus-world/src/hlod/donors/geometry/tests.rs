use std::fs;
use std::sync::Arc;

use mundus_vfs::{Mount, publish};

use crate::placement_pages::write_pages;
use crate::{SpaceScene, Terrain, TerrainSample, WORLD_FORMAT_VERSION};

use super::*;
use crate::hlod::donors::tests::{files, world};

pub(super) const SCOPE: Bounds = Bounds {
    min: [0.0, -3.0, 0.0],
    max: [256.0, 3.0, 256.0],
};
pub(super) const RECIPE: DonorRecipe<'_> = DonorRecipe {
    name: "planar-donor",
    version: 1,
    profile: "test",
    tier: 1,
};
pub(super) const GRANT: DonorReadGrant = DonorReadGrant {
    max_payload_bytes: 1_000_000,
    max_buffer_bytes: 2_000_000,
};

pub(super) fn place(id: &str, x: f32) -> Placement {
    Placement {
        id: id.into(),
        base: "tree".into(),
        pose: Pose {
            translation: [x, 0.0, 8.0],
            ..Pose::IDENTITY
        },
        marker: None,
        origin: None,
    }
}

pub(super) fn fixture() -> (tempfile::TempDir, PlacementPages) {
    fixture_with_neighbor_pose(-0.5)
}

pub(super) fn fixture_with_neighbor_pose(x: f32) -> (tempfile::TempDir, PlacementPages) {
    fixture_with_placements(vec![
        place("crosses", x),
        place("owner-mate", -20.0),
        place("inside", 10.0),
    ])
}

pub(super) fn fixture_with_placements(
    placements: Vec<Placement>,
) -> (tempfile::TempDir, PlacementPages) {
    let temp = tempfile::tempdir().unwrap();
    let loose = temp.path().join("loose");
    let pack = temp.path().join("pack");
    fs::create_dir(&loose).unwrap();
    files(&loose);
    let mut world = world();
    world.spaces[0].bounds = Bounds {
        min: [-300.0; 3],
        max: [300.0; 3],
    };
    world.base_objects.push(BaseObject {
        id: "unselected".into(),
        ..world.base_objects[0].clone()
    });
    let terrain = Terrain {
        origin: [-32.0, 0.0],
        spacing: 1.0,
        dimensions: [65, 17],
        samples: vec![
            TerrainSample {
                height: 1.25,
                material: 7
            };
            65 * 17
        ],
    };
    let layout = TerrainLayout::from(&terrain);
    let mut write = |key: &str, bytes: &[u8]| {
        let path = loose.join(key);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, bytes)
    };
    let scene = SpaceScene {
        version: WORLD_FORMAT_VERSION,
        space: "coast".into(),
        placements,
        terrain: None,
        terrain_pages: Some(layout),
        sun: None,
        water_surfaces: Vec::new(),
        grass_patches: vec![GrassPatch {
            id: "meadow".into(),
            min: [0.0, 0.0],
            max: [2.0, 2.0],
            density: 24.0,
            seed: 42,
            blade_height: [0.12, 0.28],
            blade_width: 0.055,
            color: [0.2, 0.55, 0.1],
            terrain_materials: vec![7],
        }],
    };
    write_pages(
        scene,
        &world,
        &world.spaces[0],
        &world.geometry_lookup(),
        &mut write,
    )
    .unwrap();
    for coord in layout.pages() {
        let body = layout
            .build_page(&terrain, coord, TerrainLod::Coarse)
            .unwrap();
        write(
            &TerrainLayout::key("coast", coord, TerrainLod::Coarse),
            &body.encode(),
        )
        .unwrap();
    }
    for x in 0..2 {
        let tile = TerrainTile {
            level: 1,
            coord: [x, 0],
        };
        let body = layout.build_tile(&terrain, tile, 0).unwrap();
        write(&TerrainLayout::tile_key("coast", tile), &body.encode()).unwrap();
    }
    publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &pack).unwrap();
    let vfs = Vfs::new(vec![Mount::packed(&pack).unwrap()]);
    let pages = PlacementPages::read(&vfs, Arc::new(world), "coast").unwrap();
    (temp, pages)
}

pub(super) fn terrain(
    detail: TerrainDetail,
    colors: &BTreeMap<u16, [f32; 3]>,
) -> TerrainPolicy<'_> {
    TerrainPolicy {
        detail,
        appearance: TerrainAppearance {
            colors_linear: colors,
            grass_halo_meters: 16.0,
            source_fingerprint: [3; 32],
        },
    }
}

#[test]
fn owner_closure_keeps_crossing_rows_and_reuses_one_real_masked_lod() {
    let (_dir, pages) = fixture();
    let colors = BTreeMap::from([(7, [0.2, 0.3, 0.4])]);
    let GeometryBuild::Product(result) = build(
        &pages,
        SCOPE,
        RECIPE,
        |_| Some((1, 1)),
        Some(terrain(TerrainDetail::Pages(TerrainLod::Coarse), &colors)),
        PartialCoverage::Reject,
        GRANT,
    )
    .unwrap() else {
        panic!("expected closed geometry");
    };
    assert!(result.coverage_gaps().is_empty());
    assert_eq!(result.donors().len(), 1);
    assert_eq!(result.pages().len(), 2);
    assert_eq!(result.pages()[0].id.cell, [-1, 0]);
    assert_eq!(result.pages()[0].batches[0].placements[1].id, "owner-mate");
    assert_eq!(
        result.pages()[1].batches[0].donor,
        result.pages()[0].batches[0].donor
    );
    assert_eq!(result.donors()[0].data.geometry.indices, [0, 1, 2]);
    assert_eq!(
        result.donors()[0].data.texture_tail_rgba8.as_deref(),
        Some(&[1, 2, 3, 255][..])
    );
    assert!(
        result
            .terrain()
            .iter()
            .flat_map(|p| &p.page.vertices)
            .all(|v| v.position[1] == 1.25 && v.material == 7)
    );
    assert!(
        result
            .terrain()
            .iter()
            .any(|p| matches!(p.address, TerrainAddress::Page([0, 0], _)))
    );
    assert_eq!(result.terrain_appearance().unwrap().colors_linear, colors);
    assert!(result.reads().placement_bytes > 0 && result.reads().terrain_bytes > 0);
}

#[test]
fn preview_and_budget_cannot_claim_complete_source_coverage() {
    let (_dir, pages) = fixture();
    let result = build(
        &pages,
        SCOPE,
        RECIPE,
        |_| None,
        None,
        PartialCoverage::Reject,
        GRANT,
    )
    .unwrap();
    assert!(matches!(result, GeometryBuild::Uncovered(gaps)
        if gaps.contains(&CoverageGap::TerrainPolicyMissing)
            && gaps.contains(&CoverageGap::MissingSelection("tree".into()))));
    let no_colors = BTreeMap::new();
    let GeometryBuild::Product(partial) = build(
        &pages,
        SCOPE,
        RECIPE,
        |_| Some((1, 1)),
        Some(terrain(TerrainDetail::Overview(1), &no_colors)),
        PartialCoverage::Preview,
        GRANT,
    )
    .unwrap() else {
        panic!("expected explicit preview");
    };
    assert_eq!(
        partial.coverage_gaps(),
        &[CoverageGap::TerrainMaterialMissing(7)]
    );
    assert_eq!(partial.terrain().len(), 2);
    assert!(matches!(
        partial.terrain()[0].address,
        TerrainAddress::Tile(TerrainTile { level: 1, .. })
    ));
    assert!(
        build(
            &pages,
            SCOPE,
            RECIPE,
            |_| Some((1, 1)),
            None,
            PartialCoverage::Preview,
            DonorReadGrant {
                max_payload_bytes: 1,
                ..GRANT
            },
        )
        .is_err()
    );
}

#[test]
#[ignore = "requires the pinned Coastal packs and viewer configuration via MUNDUS_COASTAL_INPUTS"]
fn cooked_coastal_shore_scope() {
    use std::path::PathBuf;

    use crate::{BaseGeometry, TextureLayout, WORLD_INDEX_KEY, WorldIndex};

    let root = PathBuf::from(std::env::var_os("MUNDUS_COASTAL_INPUTS").expect("MundusEngine root"));
    let mounts = [
        "target/cooked-placement-pages/coastal-pack",
        "artifacts/rtgi-120/far-sun-runtime/spawn-pack",
        "artifacts/rtgi-120/sun-horizon-wide/union-pack",
    ]
    .map(|path| Mount::packed(&root.join(path)).unwrap());
    let vfs = Vfs::new(mounts.into());
    let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let pages = PlacementPages::read(&vfs, world.clone(), "coastal-highlands").unwrap();
    let space = pages.space().bounds;
    let scope = Bounds {
        min: [9472.0, space.min[1], 4864.0],
        max: [9728.0, space.max[1], 5120.0],
    };
    let config =
        fs::read(root.join(
            "artifacts/lighting/recovery/resume-v2/c2-overlap-3-native-01/viewer-config.json",
        ))
        .unwrap();
    let settings: serde_json::Value = serde_json::from_slice(&config).unwrap();
    let colors: BTreeMap<u16, [f32; 3]> =
        serde_json::from_value(settings["terrain_colors"].clone()).unwrap();
    let colors = colors
        .into_iter()
        .map(|(id, rgb)| {
            (
                id,
                rgb.map(|value: f32| {
                    if value <= 0.04045 {
                        value / 12.92
                    } else {
                        ((value + 0.055) / 1.055).powf(2.4)
                    }
                }),
            )
        })
        .collect();
    let mut metadata_budget = HlodReadBudget::new(0);
    let plan = codec::plan(
        &pages,
        scope,
        DonorRecipe {
            profile: "coastal-shore",
            ..RECIPE
        },
        |base| {
            let base = world.base_objects.iter().find(|b| b.id == base)?;
            let BaseGeometry::Mesh { mesh } = &base.geometry else {
                return None;
            };
            let asset = world.meshes.iter().find(|asset| asset.id == *mesh)?;
            let mid = base
                .base_color_texture
                .as_ref()
                .and_then(|id| world.textures.iter().find(|asset| asset.id == *id))
                .and_then(|asset| TextureLayout::new(asset.width, asset.height))
                .map_or(0, |layout| (layout.mip_count() - 1).min(3));
            Some((asset.lods.len() - 1, mid))
        },
        Some(TerrainPolicy {
            detail: TerrainDetail::Overview(1),
            appearance: TerrainAppearance {
                colors_linear: &colors,
                grass_halo_meters: 16.0,
                source_fingerprint: *blake3::hash(&config).as_bytes(),
            },
        }),
        &mut metadata_budget,
    )
    .unwrap()
    .expect("closed Coastal metadata");
    assert_eq!(metadata_budget.used_bytes(), 0);
    let grant = DonorReadGrant {
        max_payload_bytes: 32 * 1024 * 1024,
        max_buffer_bytes: 96 * 1024 * 1024,
    };
    let result = plan.build(grant).unwrap();
    let mut reference = Vec::new();
    plan.write_reference(&result, &mut reference, 4 * 1024 * 1024)
        .unwrap();
    let receipt = ResourceFingerprint {
        len: reference.len() as u64,
        digest: *blake3::hash(&reference).as_bytes(),
    };
    let reopened = plan
        .reopen(&reference, receipt, receipt.len, grant)
        .unwrap();
    assert_eq!(result.pages(), reopened.pages());
    assert_eq!(result.terrain_appearance(), reopened.terrain_appearance());
    assert_eq!(reopened.reads().placement_bytes, 0);
    assert_eq!(reopened.reads().environment_bytes, 0);
    println!(
        "Coastal reference bytes {} / warm {:?}",
        receipt.len,
        reopened.reads()
    );
    assert!(result.coverage_gaps().is_empty());
    assert!(result.pages().iter().any(|page| page.id.cell == [37, 19]));
    assert!(result.pages().iter().any(|page| page.id.cell != [37, 19]));
    assert!(!result.terrain().is_empty());
    assert!(
        result
            .donors()
            .iter()
            .any(|donor| donor.base.id == "coast-spruce-crown")
    );
    let draws = result
        .pages()
        .iter()
        .map(|page| page.batches.len())
        .sum::<usize>();
    let instance_count = result
        .pages()
        .iter()
        .map(|page| page.source_placements)
        .sum::<usize>();
    let instances = result
        .pages()
        .iter()
        .flat_map(|page| &page.batches)
        .map(|batch| batch.placements.len())
        .sum::<usize>();
    assert_eq!(instances, instance_count);
    let refs = result
        .pages()
        .iter()
        .flat_map(|page| &page.batches)
        .map(|batch| {
            result.donors()[batch.donor].data.geometry.indices.len() as u64
                * batch.placements.len() as u64
        })
        .sum::<u64>();
    println!(
        "Coastal shore 37,19: {} owner pages, {instances} instances, {draws} batches, {} donor bodies, {refs} instanced index references, {} terrain tiles, {} terrain indices, materials {:?}, {} related grass patches; {:?}",
        result.pages().len(),
        result.donors().len(),
        result.terrain().len(),
        result
            .terrain()
            .iter()
            .map(|terrain| terrain.page.indices.len())
            .sum::<usize>(),
        result
            .terrain_appearance()
            .unwrap()
            .colors_linear
            .keys()
            .collect::<Vec<_>>(),
        result.terrain_appearance().unwrap().grass_patches.len(),
        result.reads(),
    );
}
