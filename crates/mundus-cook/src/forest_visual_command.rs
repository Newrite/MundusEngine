use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Instant;

use mundus_cook::hlod::forest_tiers::ForestTierPolicy;
use mundus_cook::hlod::{dedicated_output, forest_visual};
use mundus_cook::mesh::forest_lods;
use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::hlod::HlodNode;
use mundus_world::hlod::forest_geometry::FAR_FOREST_LEVELS;

const USAGE: &str = "usage: mundus-cook forest-visual [--node <width> <x> <z>] <output-pack> <source-pack> [overlay-pack ...]";

pub(super) fn run(args: &[PathBuf]) -> Result<(), Box<dyn Error>> {
    let (selected, args) = match args {
        [flag, width, x, z, rest @ ..] if flag == Path::new("--node") => {
            let width = width.to_str().ok_or(USAGE)?.parse::<u32>()?;
            let level = FAR_FOREST_LEVELS
                .into_iter()
                .find(|level| level.width_meters() == width)
                .ok_or("visual forest tier width must be 256, 512, or 1024 metres")?;
            let node = HlodNode::new(
                level,
                [
                    x.to_str().ok_or(USAGE)?.parse()?,
                    z.to_str().ok_or(USAGE)?.parse()?,
                ],
            )?;
            (Some(node), rest)
        }
        _ => (None, args),
    };
    let [output, base, overlays @ ..] = args else {
        return Err(USAGE.into());
    };
    let inputs = std::iter::once(base).chain(overlays).map(PathBuf::as_path);
    let output = dedicated_output(output, inputs.clone())?;
    let mounts = inputs
        .map(Mount::packed)
        .collect::<std::io::Result<Vec<_>>>()?;
    let source = Vfs::new(mounts.clone());
    std::fs::create_dir_all(&output)?;
    let stage = tempfile::Builder::new()
        .prefix(".forest-visual-")
        .tempdir_in(&output)?;
    let cache = output.join(".cook-cache");
    let start = Instant::now();
    let policy = ForestTierPolicy::read_optional(&source)?
        .ok_or("effective forest tier policy is missing")?;
    let (_, recipe, record_bytes) = policy.geometry_source();
    std::fs::create_dir_all(&cache)?;
    let geometry = forest_lods::reconcile(
        &mounts,
        recipe,
        &cache.join("far-geometry"),
        record_bytes,
        || true,
    )?;
    let stats = forest_visual::cook_packed(&geometry.vfs, stage.path(), &cache, selected)?;
    let packed = publish(&Vfs::new(vec![Mount::loose(stage.path())?]), &output)?;
    println!(
        "Visual forest cook {stats:?} {packed:?} seconds={:.2}",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}
