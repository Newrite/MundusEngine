//! Measure accepted Records, native preparation and private placement products.
#[path = "../../../tools/bench/heap_meter.rs"]
mod heap_meter;

use std::{
    collections::BTreeSet,
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use heap_meter::{Cost, measure};
use mundus_cook::{hlod::dedicated_output, mesh::vegetation, records::prepare_catalog};
use mundus_records::{Registry, storage::RecordStore};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    NativeWorld, PackedPlacementSource, PackedPlacementStartup, PlacementLookupOutcome,
    WORLD_INDEX_KEY, WorldIndex,
};
use serde_json::{Value, json};

const USAGE: &str = "native_world_cost <packed-world> <private-cache> \
    [--records-overlay PACK]... [--grants FILE] [--room SPACE]... [--lookup SPACE/ID]...";

struct Arguments {
    pack: PathBuf,
    cache: PathBuf,
    overlays: Vec<PathBuf>,
    grants: Option<PathBuf>,
    rooms: BTreeSet<String>,
    lookups: Vec<(String, String)>,
}

impl Arguments {
    fn parse() -> Result<Self, Box<dyn Error>> {
        let mut args = std::env::args_os().skip(1);
        let mut parsed = Self {
            pack: args.next().ok_or(USAGE)?.into(),
            cache: args.next().ok_or(USAGE)?.into(),
            overlays: Vec::new(),
            grants: None,
            rooms: BTreeSet::new(),
            lookups: Vec::new(),
        };
        while let Some(flag) = args.next() {
            let value = args.next().ok_or(USAGE)?;
            match flag.to_str() {
                Some("--records-overlay") => parsed.overlays.push(value.into()),
                Some("--grants") if parsed.grants.is_none() => parsed.grants = Some(value.into()),
                Some("--room") => {
                    parsed.rooms.insert(value.into_string().map_err(|_| USAGE)?);
                }
                Some("--lookup") => {
                    let (space, id) = value
                        .to_str()
                        .and_then(|value| value.split_once('/'))
                        .ok_or(USAGE)?;
                    parsed.lookups.push((space.into(), id.into()));
                }
                _ => return Err(USAGE.into()),
            }
        }
        Ok(parsed)
    }

    fn roots(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.pack.as_path()).chain(self.overlays.iter().map(PathBuf::as_path))
    }
}

fn memory(cost: &Cost) -> Value {
    json!({
        "elapsed_ns": cost.elapsed_ns,
        "live_before_bytes": cost.live_before,
        "live_after_bytes": cost.live_after,
        "peak_live_bytes": cost.peak,
        "retained_bytes": cost.live_after.saturating_sub(cost.live_before),
        "extra_peak_bytes": cost.peak.saturating_sub(cost.live_before.max(cost.live_after)),
        "allocation_calls": cost.allocation_calls,
    })
}

fn hex(digest: [u8; 32]) -> String {
    blake3::Hash::from_bytes(digest).to_hex().to_string()
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = Arguments::parse()?;
    let cache = dedicated_output(&args.cache, args.roots())?;
    let native_cache = cache.join("native-catalog");
    let placement_cache = cache.join("placements");
    let (mounted, mount_cost) = measure(|| -> Result<_, Box<dyn Error>> {
        let asset_mount = Mount::packed(&args.pack)?;
        let mut record_mounts = vec![asset_mount.clone()];
        for path in &args.overlays {
            record_mounts.push(Mount::packed(path)?);
        }
        Ok((Vfs::new(vec![asset_mount]), Vfs::new(record_mounts)))
    });
    let (assets, records) = mounted?;
    let policy = match &args.grants {
        Some(path) => fs::read(path)?,
        None => PackedPlacementStartup::read_bytes(&assets)?,
    };
    let budget = PackedPlacementStartup::from_bytes(&policy)?.budget;
    let per_room = budget.per_room();
    let (header, header_cost) = measure(|| -> Result<_, Box<dyn Error>> {
        let length = assets.resource_len(WORLD_INDEX_KEY)?;
        if length > budget.world_bytes.get() {
            return Err("world index exceeds startup grant".into());
        }
        let bytes = assets.read_range_exact_measured(WORLD_INDEX_KEY, 0..length, length)?;
        Ok(Arc::new(WorldIndex::from_bytes(&bytes.bytes)?))
    });
    let header = header?;
    let (store, record_cost) = measure(|| RecordStore::open(&records, &Registry::new()));
    let store = store?.ok_or("packed world has no accepted Records")?;
    let timings = store.open_timings();
    let layout = store.layout_stats();
    let (prepared, native_cost) = measure(|| {
        prepare_catalog(&assets, &header, &store, Some(&native_cache)).map(|product| {
            let bytes = product.product_bytes();
            (
                product.catalog,
                product.status,
                product.texture_count,
                bytes,
            )
        })
    });
    let (catalog, status, texture_count, product_bytes) = prepared?;
    let (world, world_cost) = measure(|| -> Result<_, Box<dyn Error>> {
        let world = Arc::new(NativeWorld::new(header, catalog)?);
        vegetation::open(&assets, &world)?
            .ok_or_else(|| "effective vegetation products are unavailable for this profile".into())
    });
    let world = world?;
    let (source, placement_open_cost) = measure(|| {
        PackedPlacementSource::load_prepared(&assets, budget.world_bytes.get(), world.clone())
            .map(PackedPlacementSource::with_lookup)
    });
    let mut source = source?;
    let (discovery, discovery_cost) =
        measure(|| source.discover_geometry_changes(per_room.metadata_bytes, || true));
    let discovery = discovery?;
    let selected: BTreeSet<_> = discovery
        .changed_rooms
        .iter()
        .chain(&args.rooms)
        .chain(args.lookups.iter().map(|(space, _)| space))
        .collect();
    if selected.len() > budget.max_rooms.get() {
        return Err("selected rooms exceed the startup grant".into());
    }

    let mut receipts = Vec::with_capacity(selected.len());
    let mut accepted = Vec::with_capacity(selected.len());
    for space in selected {
        let (room, resolve_cost) =
            measure(|| source.resolve(space, &assets, &placement_cache, per_room, || true));
        let room = room?;
        let (lookup, lookup_open_cost) = measure(|| room.open_lookup(per_room.metadata_bytes));
        let lookup = lookup?.ok_or("resolved private room did not prepare a locator")?;
        let mut addressed = Vec::new();
        for (_, id) in args.lookups.iter().filter(|(room, _)| room == space) {
            let (result, cost) = measure(|| lookup.prepare(id)?.read(per_room.source_bytes));
            let result = result?;
            let outcome = match result.outcome {
                PlacementLookupOutcome::Found(placement) => json!({
                    "status": "found", "placement": placement, "bounds": result.bounds,
                }),
                PlacementLookupOutcome::Removed => json!({"status": "removed"}),
                PlacementLookupOutcome::Missing => json!({"status": "missing"}),
            };
            addressed.push(json!({
                "id": id, "cost": memory(&cost), "outcome": outcome,
                "read_bytes": result.read_bytes, "bucket_bytes": result.bucket_bytes,
                "page_bytes": result.page_bytes, "override_bytes": result.override_bytes,
                "resources_read": result.resources_read,
            }));
        }
        let publication = room.publication.as_ref().map(|stats| {
            json!({
                "reused_entries": stats.entries.reused_entries,
                "written_entries": stats.entries.written_entries,
                "written_bytes": stats.entries.written_bytes,
                "new_shards": stats.entries.new_shards,
                "restored_shards": stats.entries.restored_shards,
                "removed_entries": stats.removed_entries,
                "catalog_bytes": stats.catalog_bytes,
            })
        });
        receipts.push(json!({
            "space": space,
            "resolve": memory(&resolve_cost),
            "geometry_key": hex(room.geometry_key),
            "authority": hex(room.authority),
            "page_backing": hex(room.pages.index_fingerprint().digest),
            "locator_backing": hex(room.locator_backing),
            "placements": room.pages.pages().iter().map(|page| page.placement_count).sum::<usize>(),
            "canonical_scene_bytes": room.reads.canonical_scene_bytes,
            "canonical_page_bytes": room.reads.canonical_page_bytes,
            "effective_page_bytes": room.reads.effective_page_bytes,
            "override_bytes": room.reads.override_bytes,
            "metadata_bytes": room.reads.metadata_bytes,
            "repaired": room.reads.repaired,
            "regenerated": room.reads.canonical_scene_bytes != 0,
            "publication": publication,
            "lookup_open": memory(&lookup_open_cost),
            "lookup_metadata_bytes": lookup.metadata_read_bytes(),
            "lookups": addressed,
        }));
        accepted.push((room, lookup));
    }
    let values = json!({
        "world": world.id,
        "asset_pack": args.pack,
        "records_overlays": args.overlays,
        "private_cache": cache,
        "grants_blake3": blake3::hash(&policy).to_hex().to_string(),
        "world_mount": memory(&mount_cost),
        "header_open": memory(&header_cost),
        "records_open": {
            "cost": memory(&record_cost),
            "catalog_bytes": store.catalog_bytes(),
            "definitions": layout.records,
            "references": layout.record_references,
            "resolve_validate_ns": timings.resolve_and_validate.as_nanos() as u64,
            "prepare_resident_ns": timings.prepare_resident_store.as_nanos() as u64,
        },
        "native_prepare": {
            "cost": memory(&native_cost), "cache_status": format!("{status:?}"),
            "texture_dependencies": texture_count, "product_bytes": product_bytes,
        },
        "native_world": {
            "cost": memory(&world_cost), "bindings": world.bases().len(),
            "render_meshes": world.meshes().len(), "render_textures": world.textures().len(),
        },
        "placement_source_open": memory(&placement_open_cost),
        "geometry_discovery": {
            "cost": memory(&discovery_cost), "rooms_examined": discovery.rooms_examined,
            "changed_rooms": discovery.changed_rooms, "metadata_bytes": discovery.metadata_bytes,
        },
        "rooms": receipts,
    });
    println!("{}", serde_json::to_string_pretty(&values)?);
    drop(accepted);
    Ok(())
}
