use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Instant;

use mundus_cook::hlod::forest_packets::{self, ForestPacketPolicy};
use mundus_cook::hlod::forest_tiers::{
    self, ForestTierPolicy, ForestTierProgress, ForestTierWork, canopy,
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::hlod::donors::DonorResolver;
use mundus_world::hlod::forest_canopy::{ForestCanopyOutcome, ForestCanopyRegionBuild};
use mundus_world::hlod::forest_geometry::FAR_FOREST_LEVELS;
use mundus_world::hlod::node_packet::codec::NodePacketSource;
use mundus_world::hlod::service::{HlodProductService, HlodPublicationGrant};
use mundus_world::hlod::{HlodLevel, HlodNode, HlodRequest};
use mundus_world::{PackedPlacementSource, PackedPlacementStartup, PlacementPages, WorldError};

const USAGE: &str = "usage: mundus-cook forest-canopy [--node <width> <x> <z>] [--hlod-cache] <output> <source-pack> [overlay-pack ...]";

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
    let roots = match node {
        Some(node) => BTreeSet::from([node]),
        None => forest_roots(&pages, &lower)?,
    };
    let open_store = |grant: HlodPublicationGrant| {
        HlodProductService::open_node_packets(&output, lower.target().clone(), grant)
    };
    let lower_grant = lower.publication_grant();
    let ordinary_grant = policy.publication_grant(lower_grant);
    let open_lower = || open_store(lower_grant);
    let open = || open_store(ordinary_grant);
    let canopy_grant = recipe.publication_grant(ordinary_grant);
    let open_canopy = || open_store(canopy_grant);
    let started = Instant::now();
    let mut nodes = 0;
    let mut ready = 0;
    let mut cached = 0;
    let mut grant_limited = 0;
    let mut regions = Vec::new();
    let mut windows: Vec<_> = roots.into_iter().rev().collect();
    while let Some(window) = windows.pop() {
        if let Err(error) = policy.dependency_window([window]) {
            if node.is_some() {
                return Err(error.into());
            }
            grant_limited += 1;
            defer_to_children(window, &mut windows, &error.to_string());
            continue;
        }
        let mut work = ForestTierWork::start(&policy, source, [window], request)?
            .ok_or("effective far forest geometry pack is missing")?;
        let mut slabs = BTreeMap::new();
        for &lower_node in work.required_slabs() {
            // One slab per reconcile respects the configured source and staged
            // write grants even in a fully populated 1024 m window.
            let retained = forest_packets::reconcile_in_store(
                &pages,
                &lower,
                &[lower_node],
                request,
                Some(lower_node),
                || true,
                || true,
                open_lower,
            )?
            .retained
            .ok_or("canonical slab disappeared before tier cooking")?;
            slabs.insert(lower_node, retained.slab);
        }
        let rows = slabs
            .values()
            .map(|slab| u64::from(slab.receipt().rows))
            .sum::<u64>();
        if rows > u64::from(policy.max_rows_per_node()) {
            let detail = format!(
                "{rows} rows exceed the {}-row tier grant",
                policy.max_rows_per_node()
            );
            if node.is_some() {
                return Err(detail.into());
            }
            grant_limited += 1;
            defer_to_children(window, &mut windows, &detail);
            continue;
        }
        let store = open()?;
        loop {
            match work.advance(&store, &slabs, || true)? {
                ForestTierProgress::Ready => break,
                ForestTierProgress::More => {}
                _ => return Err("current canonical slabs did not complete tier cooking".into()),
            }
        }
        drop(store);
        let report = work.publish(open, || true, || true)?;
        for (&tier, plan) in report.plans.iter().rev() {
            if node.is_some_and(|selected| selected != tier)
                || node.is_none() && plan.bounds().is_none()
            {
                continue;
            }
            let start = Instant::now();
            let cooked = canopy::cook_node(
                &policy,
                source,
                &report,
                tier,
                &slabs,
                &recipe,
                open_canopy,
                || true,
            )?;
            nodes += 1;
            if let ForestCanopyOutcome::Ready(proxy) = &cooked.outcome {
                regions.push(ForestCanopyRegionBuild::from_cooked(proxy, plan, &slabs)?);
                ready += 1;
            }
            cached += usize::from(cooked.cold.is_none());
            log_result(tier, cooked, start);
        }
    }
    open_canopy()?.publish_canopy_catalogue_if_current(
        source,
        request,
        regions,
        node,
        canopy_grant.write_bytes,
        || true,
    )?;
    println!(
        "Forest canopy complete nodes={nodes} ready={ready} cached={cached} grant_limited={grant_limited} seconds={:.2}",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn defer_to_children(node: HlodNode, windows: &mut Vec<HlodNode>, reason: &str) {
    println!(
        "Forest canopy {} m {:?} grant-limited ({reason})",
        node.level().width_meters(),
        node.xz()
    );
    if node.level() != HlodLevel::Cell256
        && let Some(children) = node.children()
    {
        windows.extend(children.into_iter().rev());
    }
}

fn forest_roots(
    pages: &PlacementPages,
    lower: &ForestPacketPolicy,
) -> Result<BTreeSet<HlodNode>, WorldError> {
    pages
        .pages()
        .iter()
        .filter(|page| page.bases.iter().any(|base| lower.includes_base(base)))
        .map(|page| ForestTierPolicy::affected_tiers(page.id.cell).map(|[_, _, root]| root))
        .collect()
}

fn log_result(node: HlodNode, cooked: canopy::ForestCanopyCooked, started: Instant) {
    let result = match &cooked.outcome {
        ForestCanopyOutcome::Declined => "declined".to_owned(),
        ForestCanopyOutcome::Ready(proxy) => {
            format!(
                "ready vertices={} triangles={} body_bytes={} bounds={:?}",
                proxy.mesh.vertices,
                proxy.mesh.indices / 3,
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
        started.elapsed().as_secs_f64() * 1000.0
    );
    if let Some(diagnostics) = cooked.cold {
        println!("{diagnostics:?}");
    }
}
