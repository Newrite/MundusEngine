//! Opt-in packed-data fixture. The producer calls these hooks only in test builds.
use super::{SunHorizon, SunHorizonSource, TerrainLod, TerrainTile};
use mundus_vfs::{Mount, Vfs};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{cell::RefCell, error::Error, fs, path::PathBuf};

struct Probe {
    goals: [Vec<f32>; 2],
    winners: [Vec<Option<Value>>; 2],
    pending: Vec<(usize, usize)>,
    terrain: Option<(TerrainTile, Option<TerrainLod>, Option<u8>)>,
    caps: Vec<CappedEnvelope>,
    pending_caps: Vec<(usize, usize, usize)>,
}

#[derive(Serialize)]
struct CappedEnvelope {
    max_overview_level: u8,
    heights: [Vec<f32>; 2],
    first_winners: [Vec<Option<Value>>; 2],
}

thread_local! {
    // An ordinary bake and independent concurrent tests have no active observer.
    static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
}

/// Record the first strict rise to the final frozen f32 value. Equal-height
/// primitives that occur later in production traversal are additional possible ties.
pub(in crate::sun_horizon) fn candidate(side: usize, bin: usize, previous: f32, height: f32) {
    PROBE.with_borrow_mut(|probe| {
        let Some(p) = probe else { return };
        if height > previous && height == p.goals[side][bin] {
            p.pending.push((side, bin));
        }
        // A primitive below the unrestricted maximum can win a capped envelope.
        // Only Overview triangles carry a positive level here.
        let level = p.terrain.map_or(0, |(tile, _, _)| tile.level);
        for (i, cap) in p.caps.iter_mut().enumerate() {
            if level <= cap.max_overview_level && height > cap.heights[side][bin] {
                cap.heights[side][bin] = height;
                p.pending_caps.push((i, side, bin));
            }
        }
    });
}

pub(in crate::sun_horizon) fn initial_height(side: usize, bins: usize, height: f32) {
    PROBE.with_borrow_mut(|probe| {
        if let Some(p) = probe {
            for cap in &mut p.caps {
                cap.heights[side] = vec![height; bins];
                cap.first_winners[side] = vec![None; bins];
            }
        }
    });
}

pub(super) fn terrain_source(tile: TerrainTile, lod: Option<TerrainLod>, stitch: Option<u8>) {
    PROBE.with_borrow_mut(|probe| {
        if let Some(p) = probe {
            p.terrain = Some((tile, lod, stitch));
        }
    });
}

pub(super) fn end_terrain() {
    PROBE.with_borrow_mut(|probe| {
        if let Some(p) = probe {
            p.terrain = None;
        }
    });
}

fn finish_primitive(source: impl FnOnce(&Probe) -> Value) {
    PROBE.with_borrow_mut(|probe| {
        if let Some(p) = probe
            && (!p.pending.is_empty() || !p.pending_caps.is_empty())
        {
            let tag = source(p);
            for (side, bin) in p.pending.drain(..) {
                assert!(p.winners[side][bin].replace(tag.clone()).is_none());
            }
            for (i, side, bin) in p.pending_caps.drain(..) {
                p.caps[i].first_winners[side][bin] = Some(tag.clone());
            }
        }
    });
}

pub(super) fn terrain_triangle(indices: [u32; 3]) {
    finish_primitive(|p| {
        let (tile, lod, stitch) = p.terrain.expect("terrain source precedes triangle feed");
        let kind = match lod {
            Some(TerrainLod::Fine) => "fine_triangle",
            Some(TerrainLod::Coarse) => "coarse_triangle",
            None => "overview_triangle",
        };
        json!({"kind": kind, "level": tile.level, "coord": tile.coord,
               "first_stitch": stitch, "indices": indices})
    });
}

pub(super) fn primitive(source: impl FnOnce() -> Value) {
    finish_primitive(|_| source());
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    sources: Vec<PathBuf>,
    reference: PathBuf,
    space: String,
    pages: Vec<[u32; 2]>,
    bin_meters: f32,
    table_bytes: u64,
    #[serde(default)]
    max_overview_levels: Vec<u8>,
}

/// MUNDUS_SUN_HORIZON_PROBE names an explicit frozen fixture. Each printed
/// record contains one first winner per side/bin, or null for an initial bound.
#[test]
#[ignore = "requires frozen authoritative and reference packs"]
fn attribute_immutable_cooked_bins() -> Result<(), Box<dyn Error>> {
    let path = std::env::var_os("MUNDUS_SUN_HORIZON_PROBE").ok_or("missing probe fixture path")?;
    let fixture: Fixture = serde_json::from_slice(&fs::read(path)?)?;
    let mounts = fixture
        .sources
        .iter()
        .map(|path| Mount::packed(path))
        .collect::<Result<_, _>>()?;
    let vfs = Vfs::new(mounts);
    let reference = Vfs::new(vec![Mount::packed(&fixture.reference)?]);
    let mut source = SunHorizonSource::new(&vfs, &fixture.space)?;
    for coord in fixture.pages {
        let key = SunHorizon::key(&fixture.space, coord);
        let expected = reference.read(&key)?;
        let ordinary = source.bake(coord, fixture.bin_meters, fixture.table_bytes)?;
        assert_eq!(
            ordinary.to_bytes()?,
            expected,
            "ordinary frozen payload for {key}"
        );
        let winners = ordinary.heights.each_ref().map(|h| vec![None; h.len()]);
        PROBE.with_borrow_mut(|p| {
            assert!(
                p.replace(Probe {
                    goals: ordinary.heights,
                    winners,
                    pending: Vec::new(),
                    terrain: None,
                    caps: fixture
                        .max_overview_levels
                        .iter()
                        .map(|&level| CappedEnvelope {
                            max_overview_level: level,
                            heights: Default::default(),
                            first_winners: Default::default(),
                        })
                        .collect(),
                    pending_caps: Vec::new(),
                })
                .is_none()
            );
        });
        let traced = source.bake(coord, fixture.bin_meters, fixture.table_bytes);
        let probe = PROBE.with_borrow_mut(|p| p.take().unwrap());
        assert!(
            probe.pending.is_empty() && probe.pending_caps.is_empty(),
            "unattributed final polygon"
        );
        assert_eq!(
            traced?.to_bytes()?,
            expected,
            "observed frozen payload for {key}"
        );
        println!(
            "sun_horizon_attribution {}",
            json!({
                "key":key, "coord":coord, "frozen_payload_bytes":expected.len(),
                "frozen_payload_blake3":blake3::hash(&expected).to_hex().as_str(),
                "heights":probe.goals, "first_winners":probe.winners
            })
        );
        for cap in probe.caps {
            if cap.max_overview_level == u8::MAX {
                assert_eq!(cap.heights, probe.goals);
                assert_eq!(cap.first_winners, probe.winners);
            }
            println!(
                "sun_horizon_capped {}",
                json!({"coord": coord, "envelope": cap})
            );
        }
    }
    Ok(())
}
