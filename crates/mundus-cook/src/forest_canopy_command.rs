use std::collections::BTreeMap;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use mundus_cook::hlod::forest_packets::{self, ForestPacketPolicy};
use mundus_cook::hlod::forest_tiers::{
    self, ForestTierPolicy, ForestTierProgress, ForestTierWork, canopy,
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::hlod::donors::DonorResolver;
use mundus_world::hlod::forest_canopy::ForestCanopyOutcome;
use mundus_world::hlod::forest_geometry::{FAR_FOREST_LEVELS, FOREST_SOURCE_LOD};
use mundus_world::hlod::node_packet::codec::NodePacketSource;
use mundus_world::hlod::service::HlodProductService;
use mundus_world::hlod::{HlodNode, HlodRequest};
use mundus_world::{PackedPlacementSource, PackedPlacementStartup, PlacementPages};

const USAGE: &str = "usage: mundus-cook forest-canopy [--node <width> <x> <z>] <private-pack> <source-pack> [overlay-pack ...]";

pub(super) fn run(args: &[PathBuf]) -> Result<(), Box<dyn Error>> {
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
    let [output, inputs @ ..] = args else {
        return Err(USAGE.into());
    };
    if inputs.is_empty() {
        return Err(USAGE.into());
    }
    let output = mundus_cook::hlod::dedicated_output(output, inputs.iter().map(PathBuf::as_path))?;
    let mounts = inputs
        .iter()
        .map(|path| Mount::packed(path))
        .collect::<std::io::Result<Vec<_>>>()?;
    let vfs = Vfs::new(mounts);
    let Some(recipe) = canopy::ForestCanopyRecipe::read_optional(&vfs)? else {
        return Err("effective canopy recipe is missing".into());
    };
    let lower = ForestPacketPolicy::read_optional(&vfs)?
        .ok_or("effective forest packet policy is missing")?;
    let policy = ForestTierPolicy::read(&vfs, forest_tiers::POLICY_KEY)?;
    let authored = PackedPlacementStartup::from_bytes(&PackedPlacementStartup::read_bytes(&vfs)?)?;
    let placements = PackedPlacementSource::load(&vfs, authored.budget.world_bytes.get())?;
    let pages = PlacementPages::read(&vfs, placements.world().clone(), &lower.target().space)?;
    let (assets, world) = pages.source();
    let resolver = DonorResolver::new(assets, world);
    let source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe: lower.node_packet_recipe(),
    };
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let nodes = node
        .as_ref()
        .map_or_else(|| policy.startup_nodes(), std::slice::from_ref);
    let ordinary_grant = policy.publication_grant(lower.publication_grant());
    let open =
        || HlodProductService::open_node_packets(&output, lower.target().clone(), ordinary_grant);
    let canopy_grant = recipe.publication_grant(ordinary_grant);
    let open_canopy =
        || HlodProductService::open_node_packets(&output, lower.target().clone(), canopy_grant);
    for &node in nodes {
        let mut work = ForestTierWork::start(&policy, source, [node], request)?
            .ok_or("effective far forest geometry pack is missing")?;
        for &lower_node in work.required_slabs() {
            forest_packets::reconcile(
                &pages,
                &lower,
                &[lower_node],
                &output,
                request,
                || true,
                || true,
            )?;
        }
        let mut slabs = BTreeMap::new();
        let store = open()?;
        for &lower_node in work.required_slabs() {
            let slab = store
                .reopen_tier_slab(
                    source,
                    lower_node,
                    request,
                    lower.node_packet_read_grant(),
                    |_| Some(FOREST_SOURCE_LOD),
                )?
                .ok_or("canonical slab disappeared before tier cooking")?;
            slabs.insert(lower_node, Arc::new(slab));
        }
        loop {
            match work.advance(&store, &slabs, || true)? {
                ForestTierProgress::Ready => break,
                ForestTierProgress::More => {}
                _ => return Err("current canonical slabs did not complete tier cooking".into()),
            }
        }
        let report = work.publish(open, || true, || true)?;
        let start = Instant::now();
        let cooked = canopy::cook_node(
            &policy,
            source,
            &report,
            node,
            &slabs,
            &recipe,
            open_canopy,
            || true,
        )?;
        let result = match &cooked.outcome {
            ForestCanopyOutcome::Declined => "declined".to_owned(),
            ForestCanopyOutcome::Ready(proxy) => {
                let mesh = open_canopy()?.read_canopy_mesh(proxy, canopy_grant.product_bytes)?;
                format!(
                    "ready vertices={} triangles={} body_bytes={} bounds={:?}",
                    mesh.positions.len(),
                    mesh.indices.len() / 3,
                    proxy.mesh.body.len,
                    proxy.mesh.bounds
                )
            }
        };
        println!(
            "Forest canopy {} m {:?} {} {result} ms={:.1}",
            node.level().width_meters(),
            node.xz(),
            if cooked.cold.is_some() {
                "cold"
            } else {
                "warm"
            },
            start.elapsed().as_secs_f64() * 1000.0
        );
        if let Some(diagnostics) = cooked.cold {
            println!("{diagnostics:?}");
        }
    }
    Ok(())
}
