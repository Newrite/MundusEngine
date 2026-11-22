//! Compare native tile caster compaction with an independent cooked bounds witness.

use mundus_vfs::{Mount, Vfs};
use std::{error::Error, fs::OpenOptions, path::Path, sync::Arc};

#[path = "tile_compaction/gpu.rs"]
mod gpu;
#[path = "tile_compaction/inputs.rs"]
mod inputs;
#[path = "tile_compaction/raster.rs"]
mod raster;
mod shadow_tile_replay;
#[allow(
    dead_code,
    reason = "this fixture measures caster compaction before atlas publication"
)]
#[path = "../src/render/shadow_lod/tile_coverage.rs"]
mod tile_coverage;
#[allow(dead_code, reason = "the fixture uses a separate packed draw witness")]
#[path = "../src/render/shadow_lod/tile_draws.rs"]
mod tile_draws;
#[path = "../src/render/shadow_lod/tile_geometry.rs"]
mod tile_geometry;
#[allow(
    dead_code,
    reason = "this fixture measures caster compaction before atlas publication"
)]
#[path = "../src/render/shadow_lod/tile_pages.rs"]
mod tile_pages;
#[allow(
    dead_code,
    reason = "this fixture measures caster compaction before atlas publication"
)]
#[path = "../src/render/shadow_lod/tile_payload.rs"]
mod tile_payload;
#[path = "../src/render/shadow_lod/tile_pipeline.rs"]
mod tile_pipeline;

const SCRATCH_LIMIT: u64 = 8 << 20;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let pack = args.next().ok_or("expected canonical cooked pack")?;
    let output = args.next().ok_or("expected new JSON report path")?;
    let mut low_sun = false;
    let mut depth_proof = false;
    for flag in args {
        match flag.to_str() {
            Some("--five-degrees") if !low_sun => low_sun = true,
            Some("--depth-proof") if !depth_proof => depth_proof = true,
            _ => return Err("expected --five-degrees and/or --depth-proof".into()),
        }
    }
    let source = tile_payload::ShadowPageSource::open(
        Vfs::new(vec![Mount::packed(Path::new(&pack))?]),
        "coastal-highlands",
    )
    .map_err(|error| format!("{error:?}"))?;
    let digest = source
        .packed_digest()
        .into_iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let grid = Arc::new(inputs::grid(low_sun)?);
    let cases = inputs::cases(&source, grid, low_sun, depth_proof)?;
    if !cases
        .iter()
        .any(|case| case.kind == "dense" && !case.bounds.is_empty())
        || !cases
            .iter()
            .any(|case| case.kind == "empty" && case.bounds.is_empty())
    {
        return Err("expected a dense and an authoritatively empty cooked column".into());
    }
    let results = gpu::run(cases, &source, low_sun)?;
    let accepted = results.iter().all(|report| report.accepted);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    serde_json::to_writer_pretty(
        file,
        &serde_json::json!({
            "packed_source_digest": digest,
            "cases": results,
        }),
    )?;
    if !accepted {
        return Err("tile compaction did not match its cooked geometry witness".into());
    }
    Ok(())
}
