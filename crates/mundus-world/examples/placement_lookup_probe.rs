use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    PackedPlacementSource, PackedPlacementStartup, Placement, PlacementLookup,
    PlacementLookupOutcome, PlacementPageId, ResolvedPlacements,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

struct Meter;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Each operation forwards its original pointer and layout to System.
// The meter tracks requested sizes. It never uses the pointers itself.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller guarantees a valid layout.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller guarantees a valid layout.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        // SAFETY: The caller owns an allocation previously made with this layout.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, old: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: The caller owns the old allocation and supplies a valid new size.
        let ptr = unsafe { System.realloc(ptr, old, new_size) };
        if !ptr.is_null() {
            if new_size >= old.size() {
                allocated(new_size - old.size());
            } else {
                LIVE.fetch_sub(old.size() - new_size, Relaxed);
            }
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: Meter = Meter;

fn allocated(bytes: usize) {
    PEAK.fetch_max(LIVE.fetch_add(bytes, Relaxed) + bytes, Relaxed);
}

#[derive(Serialize)]
struct Cost {
    elapsed_ns: u64,
    live_before: usize,
    live_after: usize,
    peak: usize,
}

fn measure<T>(op: impl FnOnce() -> T) -> (T, Cost) {
    let live_before = LIVE.load(Relaxed);
    PEAK.store(live_before, Relaxed);
    let start = Instant::now();
    let result = op();
    let elapsed_ns = start.elapsed().as_nanos() as u64;
    let live_after = LIVE.load(Relaxed);
    let peak = PEAK.load(Relaxed);
    (
        result,
        Cost {
            elapsed_ns,
            live_before,
            live_after,
            peak,
        },
    )
}

#[derive(Deserialize, Serialize)]
struct Oracle {
    authority: String,
    placements: u64,
    pages: usize,
    multi_page_samples: usize,
    samples: Vec<Expected>,
}

#[derive(Deserialize, Serialize)]
struct Expected {
    placement: Placement,
    effective_page: PlacementPageId,
    locator_bucket: u8,
}

fn enumerate(room: &ResolvedPlacements) -> Result<Oracle, Box<dyn Error>> {
    let mut pages: Vec<_> = room.pages.pages().iter().collect();
    let multi_page_cells: HashSet<_> = pages
        .windows(2)
        .filter(|pair| pair[0].id.cell == pair[1].id.cell)
        .map(|pair| pair[0].id.cell)
        .collect();
    // Visit multi-page cells first. Each sampled page gets a separate bucket so that
    // a first lookup never deliberately reuses a bucket touched by an earlier sample.
    pages.sort_by_cached_key(|page| {
        let [x, z] = page.id.cell;
        let mut hash = blake3::Hasher::new();
        hash.update(&x.to_le_bytes());
        hash.update(&z.to_le_bytes());
        hash.update(&page.id.shard.to_le_bytes());
        (
            !multi_page_cells.contains(&page.id.cell),
            *hash.finalize().as_bytes(),
        )
    });
    let mut ids = HashSet::new();
    let mut samples = BTreeMap::new();
    for page in pages {
        let mut sampled = false;
        for placement in room.pages.read_page(page.id)? {
            if !ids.insert(placement.id.clone()) {
                return Err(format!("duplicate effective placement {}", placement.id).into());
            }
            let locator_bucket = blake3::hash(placement.id.as_bytes()).as_bytes()[0];
            if !sampled && !samples.contains_key(&locator_bucket) {
                samples.insert(
                    locator_bucket,
                    Expected {
                        placement,
                        effective_page: page.id,
                        locator_bucket,
                    },
                );
                sampled = true;
            }
        }
    }
    let placements = ids.len() as u64;
    if placements == 0 || placements != room.pages.placement_count() {
        return Err("effective page enumeration differs from the accepted index".into());
    }
    let samples: Vec<_> = samples.into_values().collect();
    Ok(Oracle {
        authority: blake3::Hash::from_bytes(room.authority)
            .to_hex()
            .to_string(),
        placements,
        pages: room.pages.pages().len(),
        multi_page_samples: samples
            .iter()
            .filter(|sample| multi_page_cells.contains(&sample.effective_page.cell))
            .count(),
        samples,
    })
}

#[derive(Serialize)]
struct Query {
    cost: Cost,
    read_grant: u64,
    working_memory_bound: u64,
    resources_read: usize,
    read_bytes: u64,
    bucket_bytes: u64,
    page_bytes: u64,
    override_bytes: u64,
}

fn lookup_sample(
    lookup: &Arc<PlacementLookup>,
    expected: &Expected,
) -> Result<Query, Box<dyn Error>> {
    let (result, cost) = measure(|| {
        let request = lookup.prepare(&expected.placement.id)?;
        let read_grant = request.read_bound();
        let working_memory_bound = request.working_memory_bound();
        let result = request.into_owned().read(read_grant)?;
        Ok::<_, mundus_world::WorldError>((result, read_grant, working_memory_bound))
    });
    let (result, read_grant, working_memory_bound) = result?;
    if !matches!(result.outcome, PlacementLookupOutcome::Found(row) if row == expected.placement) {
        return Err(format!(
            "lookup disagrees with effective page for {}",
            expected.placement.id
        )
        .into());
    }
    let winner = result.override_bytes > 0;
    let expected_resources = if winner { 1 } else { 2 };
    if result.resources_read != expected_resources
        || result.read_bytes != result.bucket_bytes + result.page_bytes + result.override_bytes
        || result.read_bytes > read_grant
        || (winner && (result.bucket_bytes != 0 || result.page_bytes != 0))
        || (!winner && (result.bucket_bytes == 0 || result.page_bytes == 0))
    {
        return Err(format!(
            "lookup exceeded its read contract for {}",
            expected.placement.id
        )
        .into());
    }
    Ok(Query {
        cost,
        read_grant,
        working_memory_bound,
        resources_read: result.resources_read,
        read_bytes: result.read_bytes,
        bucket_bytes: result.bucket_bytes,
        page_bytes: result.page_bytes,
        override_bytes: result.override_bytes,
    })
}

fn distribution(values: impl IntoIterator<Item = u64>) -> serde_json::Value {
    let mut values: Vec<_> = values.into_iter().collect();
    values.sort_unstable();
    let n = values.len();
    let quantile = |percent: usize| {
        let rank = (n * percent).div_ceil(100);
        rank.checked_sub(1).map(|i| values[i])
    };
    json!({
        "count": n,
        "min": values.first(),
        "p50": quantile(50),
        "p95": quantile(95),
        "max": values.last(),
    })
}

#[derive(Serialize)]
struct Sample<'a> {
    id: &'a str,
    effective_page: PlacementPageId,
    first_touch: Query,
    repeat: Query,
}

fn summarize<'a>(queries: impl Iterator<Item = &'a Query> + Clone) -> serde_json::Value {
    json!({
        "elapsed_ns": distribution(queries.clone().map(|q| q.cost.elapsed_ns)),
        "additional_peak_heap_bytes": distribution(
            queries.clone().map(|q| q.cost.peak.saturating_sub(q.cost.live_before) as u64)
        ),
        "heap_peaks_over_working_bound": queries.clone().filter(|q| {
            q.cost.peak.saturating_sub(q.cost.live_before) as u64 > q.working_memory_bound
        }).count(),
        "read_bound_bytes": distribution(queries.clone().map(|q| q.read_grant)),
        "working_memory_bound_bytes": distribution(queries.clone().map(|q| q.working_memory_bound)),
        "resources_read": distribution(queries.clone().map(|q| q.resources_read as u64)),
        "verified_read_bytes": distribution(queries.clone().map(|q| q.read_bytes)),
        "bucket_bytes": distribution(queries.clone().map(|q| q.bucket_bytes)),
        "page_bytes": distribution(queries.clone().map(|q| q.page_bytes)),
        "override_bytes": distribution(queries.map(|q| q.override_bytes)),
    })
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [mode, cache, manifest, packs @ ..] = args.as_slice() else {
        return Err("usage: placement_lookup_probe <oracle|baseline|measure> <cache-dir> <oracle.json> <PACK>...".into());
    };
    let Some(mode @ ("oracle" | "baseline" | "measure")) = mode.to_str() else {
        return Err("expected oracle, baseline or measure".into());
    };
    if packs.is_empty() {
        return Err("expected at least one packed mount".into());
    }

    let mounts: Vec<_> = packs
        .iter()
        .map(|path| Mount::packed(path))
        .collect::<Result<_, _>>()?;
    let mount_catalogs: Vec<_> = packs
        .iter()
        .zip(&mounts)
        .map(|(path, mount)| {
            json!({
                "path": path,
                "catalog": mount.catalog_digest().map(|d| blake3::Hash::from_bytes(d).to_hex().to_string())
            })
        })
        .collect();
    let vfs = Vfs::new(mounts);
    let settings = PackedPlacementStartup::from_bytes(&PackedPlacementStartup::read_bytes(&vfs)?)?;
    let budget = settings.budget.per_room();
    let source = PackedPlacementSource::load(&vfs, settings.budget.world_bytes.get())?;
    let source = if mode == "measure" {
        source.with_lookup()
    } else {
        source
    };
    let world = &source.world().id;
    let space = &source.world().spawn.space;
    let oracle: Option<Oracle> = if mode == "oracle" {
        None
    } else {
        Some(serde_json::from_slice(&fs::read(manifest)?)?)
    };

    let (resolved, private_resolution) =
        measure(|| source.resolve(space, &vfs, cache, budget, || true));
    let resolved = resolved?;
    let authority = blake3::Hash::from_bytes(resolved.authority)
        .to_hex()
        .to_string();
    let report = json!({
        "mode": mode,
        "mounts": mount_catalogs,
        "world": world,
        "space": space,
        "authority": authority,
        "effective_placements": resolved.pages.placement_count(),
        "effective_pages": resolved.pages.pages().len(),
        "private_resolution": private_resolution,
        "private_reads": {
            "metadata_bytes": resolved.reads.metadata_bytes,
            "canonical_scene_bytes": resolved.reads.canonical_scene_bytes,
            "override_bytes": resolved.reads.override_bytes,
            "canonical_page_bytes": resolved.reads.canonical_page_bytes,
            "effective_page_bytes": resolved.reads.effective_page_bytes,
            "repaired": resolved.reads.repaired,
            "published": resolved.publication.is_some(),
        },
        "process_cache": "fresh process. The measure arm requires prepared placement authority. The OS file cache is uncontrolled.",
        "heap_counter": "requested live Rust global allocations. Excludes OS cache, allocator overhead and any internal realloc overlap.",
    });
    let Some(oracle) = oracle else {
        let oracle = enumerate(&resolved)?;
        serde_json::to_writer(fs::File::create(manifest)?, &oracle)?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    };

    if authority != oracle.authority
        || resolved.pages.placement_count() != oracle.placements
        || resolved.pages.pages().len() != oracle.pages
        || oracle.samples.is_empty()
    {
        return Err("oracle and measured placement authority differ".into());
    }
    if resolved.publication.is_some() || resolved.reads.repaired {
        return Err(
            "measurement requires a prepared, stable cache. Regenerate the oracle first".into(),
        );
    }
    if mode == "baseline" {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let remaining = budget
        .metadata_bytes
        .saturating_sub(resolved.reads.metadata_bytes);
    let (lookup, metadata_preparation) = measure(|| resolved.open_lookup(remaining));
    let lookup = lookup?.ok_or("prepared room has no immutable lookup authority")?;
    let mut samples = Vec::with_capacity(oracle.samples.len());
    for expected in &oracle.samples {
        let first_touch = lookup_sample(&lookup, expected)?;
        let repeat = lookup_sample(&lookup, expected)?;
        samples.push(Sample {
            id: &expected.placement.id,
            effective_page: expected.effective_page,
            first_touch,
            repeat,
        });
    }
    let summary = json!({
        "startup": report,
        "lookup_metadata_preparation": metadata_preparation,
        "lookup_metadata_read_bytes": lookup.metadata_read_bytes(),
        "locator_bucket_sizes_bytes": distribution(lookup.bucket_sizes()),
        "maximum_canonical_page_bytes": lookup.max_canonical_page_bytes(),
        "effective_page_sizes_bytes": distribution(resolved.pages.pages().iter().map(|page| page.byte_len())),
        "multi_page_cell_samples": oracle.multi_page_samples,
        "first_touch": summarize(samples.iter().map(|sample| &sample.first_touch)),
        "immediate_repeat": summarize(samples.iter().map(|sample| &sample.repeat)),
        "samples": samples,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}
