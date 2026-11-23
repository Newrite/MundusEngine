use super::*;
use mundus_vfs::{Mount, publish};
use std::{fs, path::Path};
use tempfile::TempDir;

const COORD: TileCoord = TileCoord { x: -2, y: -3 };
const DEPTH: [f64; 2] = [-2., 2.];
const CLIP: [f32; 16] = [
    1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 0.25, 0., 1.5, 2.5, 0.5, 1.,
];
const GRANT: CatalogGrant = CatalogGrant {
    bytes: 4096,
    tiles: 4,
};

fn identity() -> AtlasIdentity {
    AtlasIdentity {
        packed_input: [4; 32],
        world: "coastal".into(),
        space: "highlands".into(),
        raster_sun_bits: [0f32, 0., -1.].map(f32::to_bits),
        grid: AtlasGrid {
            basis_bits: [[1f64, 0., 0.], [0., 1., 0.], [0., 0., 1.]]
                .map(|axis| axis.map(f64::to_bits)),
            texel_meters_bits: 0.5f64.to_bits(),
            core_texels: 2,
            apron_texels: 1,
        },
        policy: RasterPolicy {
            caster_lod: [1; 32],
            alpha_sampling: [2; 32],
            raster_and_receiver: [3; 32],
        },
        depth_format: DepthFormat::D32FloatLe,
        depth_convention: DepthConvention::ReverseZ,
        producer_version: PRODUCER_VERSION,
    }
}

fn body(value: f32) -> Vec<u8> {
    value.to_le_bytes().repeat(16)
}

fn layer(expected: &AtlasIdentity) -> TileEntry {
    expected.tile_entry(COORD, DEPTH, CLIP, &body(0.5)).unwrap()
}

fn mount(temp: &TempDir, name: &str, files: &[(&str, &[u8])]) -> Mount {
    let loose = temp.path().join(format!("{name}-input"));
    let packed = temp.path().join(name);
    fs::create_dir(&loose).unwrap();
    for (key, body) in files {
        let path = loose.join(Path::new(key));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &packed).unwrap();
    Mount::packed(&packed).unwrap()
}

#[test]
fn newest_catalog_requires_current_input_policy_sun_and_grid_bits() {
    let expected = identity();
    let tile = layer(&expected);
    let bytes = ShadowAtlas::new(expected.clone(), vec![tile], 1)
        .unwrap()
        .to_bytes()
        .unwrap();
    let atlas = ShadowAtlas::from_bytes(&bytes, &expected, GRANT).unwrap();
    assert_eq!(atlas.tile(COORD), Some(&tile));
    assert!(tile.matches_projection(DEPTH, CLIP));
    assert!(!tile.matches_projection([DEPTH[0].next_down(), DEPTH[1]], CLIP));
    assert_eq!(atlas.to_bytes().unwrap(), bytes);
    let changes: [fn(&mut AtlasIdentity); 9] = [
        |i: &mut AtlasIdentity| i.packed_input[0] ^= 1,
        |i: &mut AtlasIdentity| i.world.push('2'),
        |i: &mut AtlasIdentity| i.space.push('2'),
        |i: &mut AtlasIdentity| i.raster_sun_bits[0] = (-0.0f32).to_bits(),
        |i: &mut AtlasIdentity| i.policy.caster_lod[0] ^= 1,
        |i: &mut AtlasIdentity| i.policy.alpha_sampling[0] ^= 1,
        |i: &mut AtlasIdentity| i.policy.raster_and_receiver[0] ^= 1,
        |i: &mut AtlasIdentity| i.grid.texel_meters_bits = 0.25f64.to_bits(),
        |i: &mut AtlasIdentity| i.grid.apron_texels += 1,
    ];
    for change in changes {
        let mut different = expected.clone();
        change(&mut different);
        assert_ne!(
            different.catalog_key().unwrap(),
            expected.catalog_key().unwrap()
        );
        assert!(ShadowAtlas::from_bytes(&bytes, &different, GRANT).is_err());
    }
    for old in [br#"{"version":0}"#.as_slice(), br#"{"version":2}"#] {
        assert!(matches!(
            ShadowAtlas::from_bytes(old, &expected, GRANT),
            Err(WorldError::Version {
                expected: FORMAT_VERSION,
                ..
            })
        ));
    }
    let mut record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    record["identity"]["producer_version"] = 0.into();
    assert!(matches!(
        ShadowAtlas::from_bytes(&serde_json::to_vec(&record).unwrap(), &expected, GRANT),
        Err(WorldError::Version {
            expected: PRODUCER_VERSION,
            ..
        })
    ));
    let mut old_producer = expected;
    old_producer.producer_version = 0;
    assert!(matches!(
        old_producer.catalog_key(),
        Err(WorldError::Version { .. })
    ));
}

#[test]
fn catalog_rejects_duplicate_reordered_malformed_or_overgrant_tiles() {
    let expected = identity();
    let tile = layer(&expected);
    let mut second = tile;
    second.coord = TileCoord { x: -10, y: -1 };
    second.clip_from_world_bits = expected.grid.projection(second.coord, DEPTH).unwrap();
    let good = ShadowAtlas::new(expected.clone(), vec![tile, second], 2).unwrap();
    let bytes = good.to_bytes().unwrap();
    assert!(
        ShadowAtlas::from_bytes(&bytes, &expected, CatalogGrant { tiles: 1, ..GRANT }).is_err()
    );
    assert!(
        ShadowAtlas::from_bytes(
            &bytes,
            &expected,
            CatalogGrant {
                bytes: bytes.len() as u64 - 1,
                ..GRANT
            }
        )
        .is_err()
    );
    assert!(ShadowAtlas::new(expected.clone(), vec![tile, tile], 2).is_err());
    assert!(ShadowAtlas::new(expected.clone(), vec![second, tile], 2).is_err());
    let mut bad = tile;
    bad.light_depth_bits.swap(0, 1);
    assert!(ShadowAtlas::new(expected.clone(), vec![bad], 1).is_err());
    bad = tile;
    bad.clip_from_world_bits[12] ^= 1;
    assert!(ShadowAtlas::new(expected.clone(), vec![bad], 1).is_err());
    bad = tile;
    bad.body_bytes += 4;
    assert!(ShadowAtlas::new(expected.clone(), vec![bad], 1).is_err());
    let mut bad_grid = expected.clone();
    bad_grid.grid.basis_bits[2][2] = (-1f64).to_bits();
    assert!(bad_grid.catalog_key().is_err());
    bad_grid = expected;
    bad_grid.grid.core_texels = u32::MAX;
    assert!(bad_grid.catalog_key().is_err());
}

#[test]
fn tile_body_is_tight_little_endian_finite_normalized_depth() {
    let expected = identity();
    for invalid_sample in [f32::NAN, f32::INFINITY, -0.5, 1.5] {
        assert!(
            expected
                .tile_entry(COORD, DEPTH, CLIP, &body(invalid_sample))
                .is_err()
        );
    }
    assert!(
        expected
            .tile_entry(COORD, DEPTH, CLIP, &body(0.5)[..63])
            .is_err()
    );
    let mut samples = body(0.5);
    samples[..4].copy_from_slice(&(-0.0f32).to_le_bytes());
    let entry = expected.tile_entry(COORD, DEPTH, CLIP, &samples).unwrap();
    assert_eq!(entry.body_bytes, 64);
    assert_eq!(entry.body_blake3, *blake3::hash(&samples).as_bytes());
    assert_ne!(entry.body_blake3, layer(&expected).body_blake3);
}

#[test]
fn packed_source_and_derived_budgeted_body_reads_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let world = mount(
        &temp,
        "world",
        &[
            (WORLD_INDEX_KEY, b"world"),
            ("placement-pages/placements", b"positions"),
            ("models/caster", b"mesh"),
        ],
    );
    let original = Vfs::new(vec![world.clone()]);
    let stamp = packed_input_stamp(&original).unwrap();
    for (name, key) in [
        ("mesh-edit", "models/caster"),
        ("pose-edit", "placement-pages/placements"),
    ] {
        let edit = mount(&temp, name, &[(key, b"changed")]);
        assert_ne!(
            stamp,
            packed_input_stamp(&Vfs::new(vec![world.clone(), edit])).unwrap()
        );
    }
    assert!(packed_input_stamp(&Vfs::new(vec![Mount::loose(temp.path()).unwrap()])).is_err());
    let mut expected = identity();
    expected.packed_input = stamp;
    let tile = layer(&expected);
    let catalog = ShadowAtlas::new(expected.clone(), vec![tile], 1)
        .unwrap()
        .to_bytes()
        .unwrap();
    let catalog_key = expected.catalog_key().unwrap();
    let tile_key = expected.tile_key(COORD).unwrap();
    let good_body = body(0.5);
    let derived = mount(
        &temp,
        "atlas",
        &[(&catalog_key, &catalog), (&tile_key, &good_body)],
    );
    let mounted = Vfs::new(vec![world.clone(), derived.clone()]);
    assert_eq!(mounted.packed_input_digest(PREFIX), Some(stamp));
    assert!(packed_input_stamp(&mounted).is_err());

    let atlas = ShadowAtlas::read(&mounted, &expected, GRANT).unwrap();
    let mut remaining = tile.body_bytes - 1;
    assert!(atlas.read_tile(&mounted, COORD, &mut remaining).is_err());
    assert_eq!(remaining, 63);
    assert_eq!(
        atlas
            .read_tile(&mounted, TileCoord { x: 3, y: -3 }, &mut remaining)
            .unwrap(),
        None
    );
    remaining += 1;
    assert_eq!(
        atlas.read_tile(&mounted, COORD, &mut remaining).unwrap(),
        Some(good_body)
    );
    assert_eq!(remaining, 0);
    let wrong_body = body(1.0);
    let overridden = mount(&temp, "bad-atlas", &[(&tile_key, &wrong_body)]);
    let corrupted = Vfs::new(vec![world, derived, overridden]);
    let mut remaining = tile.body_bytes;
    assert!(atlas.read_tile(&corrupted, COORD, &mut remaining).is_err());
    assert_eq!(remaining, 0);
}
