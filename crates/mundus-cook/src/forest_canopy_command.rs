use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Instant;

use mundus_cook::hlod::{
    forest_packets::ForestPacketPolicy,
    forest_preprocess::{ForestPreprocess, ForestPreprocessOptions},
    forest_tiers::{self, ForestTierPolicy},
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::hlod::forest_geometry::FAR_FOREST_LEVELS;
use mundus_world::hlod::{HlodNode, HlodRequest};
use mundus_world::{PackedPlacementSource, PackedPlacementStartup};

const USAGE: &str = "usage: mundus-cook forest-canopy [--node <width> <x> <z>] [--hlod-cache] <output> <source-pack> [overlay-pack ...]";

pub(super) fn run(args: &[PathBuf]) -> Result<(), Box<dyn Error>> {
    let started = Instant::now();
    let (node, args) = match args {
        [flag, width, x, z, args @ ..] if flag == Path::new("--node") => {
            let width = width.to_str().ok_or(USAGE)?.parse::<u32>()?;
            let level = FAR_FOREST_LEVELS
                .into_iter()
                .find(|level| level.width_meters() == width)
                .ok_or("canopy tier width must be 256, 512, or 1024 metres")?;
            let node = HlodNode::new(
                level,
                [
                    x.to_str().ok_or(USAGE)?.parse()?,
                    z.to_str().ok_or(USAGE)?.parse()?,
                ],
            )?;
            (Some(node), args)
        }
        _ => (None, args),
    };
    let (game_cache, args) = match args {
        [flag, args @ ..] if flag == Path::new("--hlod-cache") => (true, args),
        _ => (false, args),
    };
    let [output, base_pack, overlays @ ..] = args else {
        return Err(USAGE.into());
    };
    let inputs: Vec<_> = std::iter::once(base_pack.as_path())
        .chain(overlays.iter().map(PathBuf::as_path))
        .collect();
    let output = if game_cache {
        mundus_cook::hlod::forest_product_store(output, base_pack, &inputs)?
    } else {
        mundus_cook::hlod::dedicated_output(output, inputs.iter().copied())?
    };
    println!("Forest canopy cache {}", output.display());
    let mounts = inputs
        .iter()
        .map(|path| Mount::packed(path))
        .collect::<std::io::Result<Vec<_>>>()?;
    let vfs = Vfs::new(mounts);
    let lower = ForestPacketPolicy::read_optional(&vfs)?
        .ok_or("effective forest packet policy is missing")?;
    let policy = ForestTierPolicy::read(&vfs, forest_tiers::POLICY_KEY)?;
    let authored = PackedPlacementStartup::from_bytes(&PackedPlacementStartup::read_bytes(&vfs)?)?;
    let resolution = Instant::now();
    let placements = PackedPlacementSource::load(&vfs, authored.budget.world_bytes.get())?;
    let placement_cache = if game_cache {
        output
            .parent()
            .ok_or("no game placement cache namespace")?
            .join("placements")
    } else {
        output.join("placements")
    };
    let effective = placements.resolve(
        &lower.target().space,
        &vfs,
        &placement_cache,
        authored.budget.per_room(),
        || true,
    )?;
    println!(
        "Forest effective placement resolution {:?} reads={:?}",
        resolution.elapsed(),
        effective.reads
    );
    let mut host = sysinfo::System::new();
    host.refresh_memory();
    let physical = host.available_memory();
    let host_budget_bytes = host
        .cgroup_limits()
        .map_or(physical, |group| physical.min(group.free_memory))
        .saturating_sub(512 << 20);
    println!("Forest canopy fit host budget bytes={host_budget_bytes}");
    let options = ForestPreprocessOptions {
        canopy: true,
        visual: false,
        host_budget_bytes,
        selected: node,
    };
    let prepared =
        ForestPreprocess::validate(&effective.pages, &lower, &policy, &output, options, &|| {
            true
        })?;
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let report = prepared.generate_with_publication(request, &|| true, || {
        println!("Forest canopy catalogue publication started");
    })?;
    println!(
        "Forest canopy complete total={:?} stats={:?}",
        started.elapsed(),
        report.stats
    );
    Ok(())
}
