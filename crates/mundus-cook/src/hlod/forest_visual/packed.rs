use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::hlod::donors::DonorResolver;
use mundus_world::hlod::node_packet::codec::NodePacketSource;
use mundus_world::hlod::service::HlodProductService;
use mundus_world::hlod::{HlodLevel, HlodNode, HlodRequest};
use mundus_world::{NativeWorld, PackedPlacementSource, PackedPlacementStartup, WorldError};

use crate::hlod::forest_packets::{self, ForestPacketPolicy};
use crate::hlod::forest_tiers::{ForestTierPolicy, ForestTierProgress, ForestTierWork};

use super::{
    VisualForestInput,
    catalogue::{VisualForestCatalogue, VisualForestRegion},
    encode_product, invalid, io,
};

#[derive(Debug, Default)]
pub struct VisualForestCookStats {
    pub ready: usize,
    pub catalogue_regions: usize,
    pub reused: usize,
    pub declined: usize,
    pub grant_limited: usize,
    pub body_bytes: u64,
    pub peak_working_grant: u64,
}

/// Stage ordinary shipped products from a checked effective packed forest. The
/// staging directory is separate from any mounted source and the destination's
/// persistent cook cache can be reopened after interruption.
pub fn cook_packed(
    vfs: &Vfs,
    stage: &Path,
    cache: &Path,
    selected: Option<HlodNode>,
) -> Result<VisualForestCookStats, WorldError> {
    cook(vfs, stage, cache, selected, true, None)
}

pub fn cook_packed_with_world(
    vfs: &Vfs,
    stage: &Path,
    cache: &Path,
    selected: Option<HlodNode>,
    world: Arc<NativeWorld>,
) -> Result<VisualForestCookStats, WorldError> {
    cook(vfs, stage, cache, selected, true, Some(world))
}

/// Reconcile current tiers and index only existing immutable visual bodies.
/// Mount this sidecar alongside the packs containing those products.
pub fn cook_catalogue(
    vfs: &Vfs,
    stage: &Path,
    cache: &Path,
    selected: Option<HlodNode>,
) -> Result<VisualForestCookStats, WorldError> {
    cook(vfs, stage, cache, selected, false, None)
}

fn cook(
    vfs: &Vfs,
    stage: &Path,
    cache: &Path,
    selected: Option<HlodNode>,
    write_bodies: bool,
    world: Option<Arc<NativeWorld>>,
) -> Result<VisualForestCookStats, WorldError> {
    let lower = ForestPacketPolicy::read_optional(vfs)?
        .ok_or_else(|| invalid("visual forest requires the current forest packet policy"))?;
    let upper = ForestTierPolicy::read_optional(vfs)?
        .ok_or_else(|| invalid("visual forest requires the current forest tier policy"))?;
    let startup = PackedPlacementStartup::read_bytes(vfs)
        .map_err(|error| io(PackedPlacementStartup::KEY, error))?;
    let startup = PackedPlacementStartup::from_bytes(&startup)?;
    let budget = startup.budget.per_room();
    let max_world_bytes = startup.budget.world_bytes.get();
    let mut placements = match world {
        Some(world) => PackedPlacementSource::load_prepared(vfs, max_world_bytes, world)?,
        None => crate::records::packed_placement_source(vfs, max_world_bytes)?,
    };
    placements.discover_geometry_changes(budget.metadata_bytes, || true)?;
    let placement_cache = cache.join("placements");
    let pages = placements
        .resolve(&lower.target().space, vfs, &placement_cache, budget, || {
            true
        })?
        .pages;
    let (assets, world) = pages.derived_source();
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
    let roots = match selected {
        Some(node) => BTreeSet::from([node]),
        None => upper.forest_roots(&pages, &lower)?,
    };
    let packets = cache.join("node-packets");
    let products = cache.join("products");
    let lower_grant = lower.publication_grant();
    let upper_grant = upper.publication_grant(lower_grant);
    let open_lower =
        || HlodProductService::open_node_packets(&packets, lower.target().clone(), lower_grant);
    let open_upper =
        || HlodProductService::open_node_packets(&packets, lower.target().clone(), upper_grant);
    let mut stats = VisualForestCookStats::default();
    let mut regions = BTreeMap::new();
    let mut shipped = BTreeSet::new();
    let mut geometry = None;
    let mut windows: Vec<_> = roots.into_iter().rev().collect();
    while let Some(root) = windows.pop() {
        if let Err(error) = upper.dependency_window([root]) {
            // A root may exceed the ordinary tier window. Its child products
            // are still useful and use the same current coverage contract.
            defer(root, selected, &error, &mut windows, &mut stats)?;
            continue;
        }
        let mut work = ForestTierWork::start(&upper, source, [root], request)?
            .ok_or_else(|| invalid("visual forest requires current far geometry"))?;
        let mut slabs = BTreeMap::new();
        for &node in work.required_slabs() {
            let slab = forest_packets::reconcile_in_store(
                &pages,
                &lower,
                &[node],
                request,
                Some(node),
                || true,
                || true,
                open_lower,
            )?
            .retained
            .ok_or_else(|| invalid("visual forest lost its reconciled lower slab"))?;
            slabs.insert(node, slab.slab);
        }
        let rows = slabs
            .values()
            .map(|slab| u64::from(slab.receipt().rows))
            .sum::<u64>();
        if rows > u64::from(upper.max_rows_per_node()) {
            let error = invalid(format!(
                "{rows} source rows exceed the ordinary forest tier grant"
            ));
            defer(root, selected, &error, &mut windows, &mut stats)?;
            continue;
        }
        let store = open_upper()?;
        loop {
            match work.advance(&store, &slabs, || true)? {
                ForestTierProgress::Ready => break,
                ForestTierProgress::More => {}
                _ => {
                    return Err(invalid(
                        "visual forest tier window did not reconcile current slabs",
                    ));
                }
            }
        }
        drop(store);
        let report = work.publish(open_upper, || true, || true)?;
        let manifest = report.geometry.fingerprint();
        if geometry
            .replace(manifest)
            .is_some_and(|old| old != manifest)
        {
            return Err(invalid(
                "visual forest catalogue geometry changed during cooking",
            ));
        }
        let mut prepared_regions = Vec::new();
        for (&node, plan) in report.plans.iter().rev() {
            if selected.is_some_and(|selected| node != selected) {
                continue;
            }
            let start = Instant::now();
            let Some(input) = VisualForestInput::new(plan, &slabs, &report.geometry)? else {
                continue;
            };
            if !write_bodies {
                let key = input.key();
                let body = match vfs.resource_fingerprint(&key, 0) {
                    Ok(read) => read.fingerprint,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        stats.declined += 1;
                        continue;
                    }
                    Err(error) => return Err(io(&key, error)),
                };
                if let Some(entry) = VisualForestRegion::from_input(&pages, plan, &input, body) {
                    regions.insert(node, entry);
                    prepared_regions.push(node);
                }
                stats.reused += 1;
                continue;
            }
            let working_bytes = input.working_bytes()?;
            let cached = input.read_cached(&products, working_bytes)?;
            let warm = cached.is_some();
            let product = match cached {
                Some(mesh) => Some(mesh),
                None => match input.build(assets, working_bytes, || true) {
                    Ok(mesh) => mesh,
                    Err(error @ WorldError::ReadGrant { .. }) => {
                        stats.grant_limited += 1;
                        println!(
                            "Visual forest {} m {:?} construction grant limited: {error}",
                            node.level().width_meters(),
                            node.xz()
                        );
                        continue;
                    }
                    Err(error) => return Err(error),
                },
            };
            let Some(mesh) = product else {
                stats.declined += 1;
                println!(
                    "Visual forest {} m {:?} declined source_rows={} source_triangles={} ms={:.1}",
                    node.level().width_meters(),
                    node.xz(),
                    input.source_rows(),
                    input.source_triangles(),
                    start.elapsed().as_secs_f64() * 1000.0
                );
                continue;
            };
            let bytes = encode_product(input.fingerprint(), &mesh, working_bytes)?;
            if !warm {
                input.write_cache(&products, &bytes, || true)?;
                stats.peak_working_grant = stats.peak_working_grant.max(working_bytes);
            }
            let key = input.key();
            crate::staged_file(stage, &key)
                .and_then(|mut file| file.write_all(&bytes))
                .map_err(|error| io(&key, error))?;
            let body = ResourceFingerprint::from_bytes(&bytes);
            if let Some(entry) = VisualForestRegion::from_input(&pages, plan, &input, body) {
                regions.insert(node, entry);
                prepared_regions.push(node);
            }
            stats.ready += 1;
            stats.reused += usize::from(warm);
            stats.body_bytes += bytes.len() as u64;
            println!(
                "Visual forest {} m {:?} ready warm={warm} source_rows={} source_triangles={} source_vertices={} vertices={} triangles={} body_bytes={} working_grant={working_bytes} key={key} ms={:.1}",
                node.level().width_meters(),
                node.xz(),
                input.source_rows(),
                input.source_triangles(),
                input.source_vertices(),
                mesh.geometry.vertices.len(),
                mesh.geometry.indices.len() / 3,
                bytes.len(),
                start.elapsed().as_secs_f64() * 1000.0
            );
        }
        if !prepared_regions.is_empty() {
            let store = open_upper()?;
            let write = |key: &str, bytes: &[u8]| {
                crate::staged_file(stage, key)
                    .and_then(|mut file| file.write_all(bytes))
                    .map_err(|error| io(key, error))
            };
            for node in upper.dependency_window(prepared_regions)? {
                if shipped.insert(node) {
                    if node.level() == HlodLevel::Cell256 {
                        store.export_slab(node, write)?;
                    }
                    store.export_tier(node, write)?;
                }
            }
        }
    }
    if let Some(geometry) = geometry {
        stats.catalogue_regions = regions.len();
        VisualForestCatalogue::write(stage, &pages, geometry, regions)?;
    }
    Ok(stats)
}

fn defer(
    node: HlodNode,
    selected: Option<HlodNode>,
    reason: &WorldError,
    windows: &mut Vec<HlodNode>,
    stats: &mut VisualForestCookStats,
) -> Result<(), WorldError> {
    if selected.is_some() {
        return Err(invalid(format!(
            "requested visual forest node exceeds a tier grant: {reason}"
        )));
    }
    stats.grant_limited += 1;
    println!(
        "Visual forest {} m {:?} tier grant limited: {reason}",
        node.level().width_meters(),
        node.xz()
    );
    if node.level() != HlodLevel::Cell256
        && let Some(children) = node.children()
    {
        windows.extend(children.into_iter().rev());
    }
    Ok(())
}
